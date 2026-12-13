fn main() {
    // 仅在 Windows 目标下，把请求管理员权限的 manifest 编译成资源并链接进 exe。
    #[cfg(target_os = "windows")]
    {
        use std::env;
        use std::path::PathBuf;
        use std::process::Command;

        // WHALE_NO_MANIFEST=1 时跳过提权 manifest（仅用于本地自动化测试）。
        if env::var("WHALE_NO_MANIFEST").ok().as_deref() == Some("1") {
            println!("cargo:warning=跳过管理员权限 manifest（WHALE_NO_MANIFEST=1）");
            return;
        }

        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let res = out_dir.join("whale_manifest.res");

        // 优先用环境变量 WINDRES 指定的工具，否则用 PATH 里的 windres。
        let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
        let status = Command::new(&windres)
            .args([
                "-i",
                manifest_dir.join("whale.rc").to_str().unwrap(),
                "-o",
                res.to_str().unwrap(),
                "-O",
                "coff",
            ])
            .current_dir(&manifest_dir)
            .status();

        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg={}", res.display());
                println!("cargo:rerun-if-changed=whale.rc");
                println!("cargo:rerun-if-changed=whale.manifest");
            }
            other => {
                // manifest 链接失败不应让整个构建失败；打印警告，托盘在普通权限下仍可能可见。
                println!("cargo:warning=windres 未能编译管理员权限 manifest: {:?}", other);
            }
        }
    }
}
