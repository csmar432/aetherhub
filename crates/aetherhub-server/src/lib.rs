pub mod admin;
pub mod cli;
pub mod connect_ops;
pub mod providers;
pub mod rpc;
pub mod state;

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn dual_port_isolation_admin_auth_and_end_to_end_gateway_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let state = state::ServerState::open(dir.path()).unwrap();

        let (admin_token, created) = state.ensure_admin_token().unwrap();
        assert!(created, "首次启动自动生成 Admin Token");
        assert!(admin_token.starts_with("nxa-"));
        let gw_key = state.gateway.api_key().unwrap();
        assert!(gw_key.starts_with("nx-"));
        assert_ne!(admin_token, gw_key, "管理口令与网关口令必须物理分离");

        // 启动 Web 管理端口（系统分配空闲端口）
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (admin_addr, _handle) =
            admin::bind_and_serve("127.0.0.1:0".parse().unwrap(), state.clone(), async move {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
        let admin_base = format!("http://{admin_addr}");
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // 0. 根路径返回内嵌的 Web 管理控制台 HTML（dist-web 已构建时 200，未构建时 503 提示）
        let ui_res = http.get(format!("{admin_base}/")).send().await.unwrap();
        assert!(
            ui_res.status() == StatusCode::OK || ui_res.status() == StatusCode::SERVICE_UNAVAILABLE
        );
        if ui_res.status() == StatusCode::OK {
            let html = ui_res.text().await.unwrap();
            assert!(html.contains("Nexus · 管理控制台"));
        }

        // 1. 未认证调用 RPC 必须 401；拿网关 API Key 冒充管理口令也必须 401
        let unauth = http
            .post(format!("{admin_base}/api/rpc/app_status"))
            .header("x-nexus-admin", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let wrong_token = http
            .post(format!("{admin_base}/api/rpc/app_status"))
            .bearer_auth(&gw_key)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            wrong_token.status(),
            StatusCode::UNAUTHORIZED,
            "网关调用口令绝不能通过管理端口鉴权"
        );

        // 2. 登录获取 HttpOnly Session Cookie，并验证缺少 X-Nexus-Admin 的跨站请求被 403 拦截
        let login_res = http
            .post(format!("{admin_base}/api/auth/login"))
            .header("x-nexus-admin", "1")
            .json(&json!({ "token": admin_token }))
            .send()
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::OK);
        let set_cookie = login_res
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        let csrf_blocked = http
            .post(format!("{admin_base}/api/rpc/app_status"))
            .header("cookie", &cookie_pair)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            csrf_blocked.status(),
            StatusCode::FORBIDDEN,
            "Cookie 会话缺少 X-Nexus-Admin 头必须按 CSRF 拒绝"
        );

        // 3. 正常管理 RPC：查 runtimeMode=server、添加 API 供应商、创建通道、启动网关、查用量
        let status_res: Value = http
            .post(format!("{admin_base}/api/rpc/app_status"))
            .header("cookie", &cookie_pair)
            .header("x-nexus-admin", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status_res["ok"], true);
        assert_eq!(status_res["data"]["runtimeMode"], "server");

        // 起一个假上游 OpenAI 服务器验证网关真实转发与记账
        let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_addr = fake_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "id": "chatcmpl-test",
                        "object": "chat.completion",
                        "model": "demo-model",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "hello from linux server" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17 }
                    }))
                }),
            );
            let _ = axum::serve(fake_listener, app).await;
        });

        let saved_provider: Value = http
            .post(format!("{admin_base}/api/rpc/key_providers_save"))
            .bearer_auth(&admin_token)
            .json(&json!({
                "input": {
                    "name": "DemoUpstream",
                    "baseUrl": format!("http://{fake_addr}/v1"),
                    "apiFormat": "openai_chat",
                    "authField": "auth_token",
                    "apiKey": "sk-demo-123456",
                    "models": ["demo-model"]
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(saved_provider["ok"], true);
        let provider_id = saved_provider["data"]["id"].as_str().unwrap().to_string();

        let created_ch: Value = http
            .post(format!("{admin_base}/api/rpc/gateway_channel_create"))
            .bearer_auth(&admin_token)
            .json(&json!({
                "input": {
                    "platform": "provider",
                    "id": "srv",
                    "label": "服务端通道",
                    "members": [provider_id]
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created_ch["ok"], true);

        // 让网关绑在随机端口并开启
        aetherhub_store::settings::set(&state.db, aetherhub_gateway::service::SETTING_PORT, &0u16)
            .unwrap();
        let gw_started: Value = http
            .post(format!("{admin_base}/api/rpc/gateway_start"))
            .bearer_auth(&admin_token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(gw_started["ok"], true);
        let gw_base = gw_started["data"]["running"]["baseUrl"]
            .as_str()
            .unwrap()
            .to_string();

        // 4. 下游客户端经推理网关端口调用 `srv/demo-model`（网关端口没有管理接口）
        assert_eq!(
            http.get(format!("{gw_base}/api/auth/session"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "推理网关端口上不存在任何管理接口"
        );

        let chat_res: Value = http
            .post(format!("{gw_base}/v1/chat/completions"))
            .bearer_auth(&gw_key)
            .json(&json!({
                "model": "srv/demo-model",
                "stream": false,
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            chat_res["choices"][0]["message"]["content"],
            "hello from linux server"
        );

        // 5. 管理台查询网关实时用量账本，核对刚跑过的那一笔请求与 Token
        let usage_res: Value = http
            .post(format!("{admin_base}/api/rpc/gateway_usage"))
            .bearer_auth(&admin_token)
            .json(&json!({ "days": 7, "tzOffsetMin": 0 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(usage_res["ok"], true);
        assert_eq!(usage_res["data"]["window"]["calls"], 1);
        assert_eq!(usage_res["data"]["window"]["inputTokens"], 12);
        assert_eq!(usage_res["data"]["window"]["outputTokens"], 5);

        // 停机后仍能从请求流查看同一笔持久记录。
        state.gateway.stop().await.unwrap();
        let recent: Value = http
            .post(format!("{admin_base}/api/rpc/gateway_recent_usage"))
            .bearer_auth(&admin_token)
            .json(&json!({ "limit": 1 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(recent["ok"], true);
        assert!(recent["data"][0]["id"].as_u64().is_some());
        assert_eq!(recent["data"], usage_res["data"]["recent"]);

        // 6. 轮换 Admin Token 后，旧 Cookie 立即失效（401）
        state.rotate_admin_token().unwrap();
        let expired_cookie = http
            .post(format!("{admin_base}/api/rpc/app_status"))
            .header("cookie", &cookie_pair)
            .header("x-nexus-admin", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(expired_cookie.status(), StatusCode::UNAUTHORIZED);

        let _ = stop_tx.send(());
    }
}
