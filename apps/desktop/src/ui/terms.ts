/**
 * 标准用词。同一个东西在全应用只有一个叫法；新写文案先查这里。
 *
 * | 概念 | 用词 | 不再用 |
 * |---|---|---|
 * | 侧栏「体验」及子项 | 体验：对话 / 绘图 / 视频 / 作品库 | 游乐场、聊天、图片、资产 |
 * | 侧栏账号那一组 | 号源 | 资产库、号源与工具 |
 * | Cursor 换号 | 切号（页面：Cursor 切号） | 换号 |
 * | 网关状态 / 动作 | 运行中、已停止；开启网关、停止网关 | 已停用、已关闭、启动本地网关 |
 * | 网关鉴权 | 访问口令；显示口令 / 隐藏口令 | 钥匙、API Key（只给外部供应商用） |
 * | 撤掉客户端配置 | 断开接入 | 还原、撤销、还原默认、还原官方 |
 * | 机器码设置 | 切号时重置机器码 | 切号时同步机器码、切换时同时重置机器码 |
 * | 补丁检测点 | 锚点（「19 个锚点 · 40 处匹配」） | 挂点 |
 * | 用量单位 | Tokens；只在极窄处用 tok | 混用 |
 * | 失败请求 | 失败 | 异常、FAILED |
 */
export const T = {
  playground: "体验",
  chat: "对话",
  image: "绘图",
  video: "视频",
  works: "作品库",
  sourcesGroup: "号源与网关",
  /** Cursor 账号页二级工具名称。 */
  cursorHub: "Cursor 工具",
  cursorSwitch: "IDE 切号",
  cursorPatch: "API 注入",
  gateway: "本地网关",
  gatewayRunning: "运行中",
  gatewayStopped: "已停止",
  gatewayStart: "开启网关",
  gatewayStop: "停止网关",
  gatewayStartNow: "立即开启网关",
  accessKey: "访问口令",
  showKey: "显示口令",
  hideKey: "隐藏口令",
  disconnect: "断开接入",
  resetMachineOnSwitch: "切号时重置机器码",
  anchor: "锚点",
  tokens: "Tokens",
  failed: "失败",
} as const;
