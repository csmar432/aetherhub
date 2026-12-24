// Windows 的 release 构建不要弹一个控制台窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    aetherhub_desktop_lib::run()
}
