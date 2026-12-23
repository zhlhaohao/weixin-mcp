//! 把 assets/icon.ico 嵌入 exe（资源管理器 / 任务栏显示的文件图标）。
//! 图标本体由 assets/gen_icons.py 从 weixin.svg 生成。
//!
//! 坑（2026-12-23，GNU 工具链 + cargo 1.100）：
//! 1. winres 把 ICO 路径原样写进 .rc，windres 在 build 目录执行时相对路径找不到，静默产出空 .rsrc。
//!    必须传绝对路径。
//! 2. winres emit 的 `cargo:rustc-link-lib=static=resource`，cargo 传给 rustc 时变成 `-l static=resource\``
//!    （末尾多一个反引号），链接器找不到 → 静默忽略。原因未明（疑似 cargo 对含 `=` 的值处理）。
//!    绕过：不用 `-l`，直接用 `rustc-link-arg-bins` 把 resource.o 当普通目标文件喂给链接器，
//!    路径用正斜杠（cargo 对含反斜杠的值加反引号包裹，正斜杠不会）。
use std::path::Path;

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let ico = Path::new(&manifest_dir).join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-changed=build.rs");

    let mut res = winres::WindowsResource::new();
    res.set_icon_with_id(&ico.display().to_string(), "1");
    res.compile().expect("embed icon");

    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let obj = Path::new(&out).join("resource.o");
    println!("cargo:rustc-link-arg-bins={}", obj.display().to_string().replace('\\', "/"));
}
