//! 编译期内嵌 `apps/desktop/dist-web` 静态资源。
//!
//! - 若 `dist-web/` 已构建，把每个文件通过 `include_bytes!` 打进二进制，单文件直接分发；
//! - 若尚未构建（例如全新克隆只跑 `cargo test`），生成空切片，不阻断 Rust 编译与单测。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        _ => "application/octet-stream",
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf, &'static str)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for path in items {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let web_path = format!("/{}", rel.to_string_lossy().replace('\\', "/"));
                let abs = fs::canonicalize(&path).unwrap_or(path.clone());
                out.push((web_path, abs, mime_for(&path)));
            }
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../apps/desktop/dist-web");
    println!("cargo:rerun-if-changed={}", dist_dir.display());

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
        for (_, abs, _) in &files {
            println!("cargo:rerun-if-changed={}", abs.display());
        }
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let mut code = String::from("pub static EMBEDDED_WEB_ASSETS: &[(&str, &[u8], &str)] = &[\n");
    for (web_path, abs, mime) in &files {
        code.push_str(&format!(
            "    ({:?}, include_bytes!({:?}), {:?}),\n",
            web_path,
            abs.to_string_lossy(),
            mime
        ));
    }
    code.push_str("];\n");
    fs::write(out_dir.join("web_assets.rs"), code).expect("write web_assets.rs");
}
