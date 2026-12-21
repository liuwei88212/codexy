use std::path::Path;
use std::process::Command;
mod build_computer_use;

fn main() {
    // Cargo 以 +N 保存定制修订号；Windows 资源、控制台、更新清单都使用同一四段版本。
    let cargo = env!("CARGO_PKG_VERSION");
    let (version, _revision) = match cargo.split_once('+') {
        Some((base, revision)) => {
            let revision = revision
                .parse::<u16>()
                .expect("定制修订号应在 1 到 65535 之间");
            assert_ne!(revision, 0, "定制修订号从 1 开始");
            let (core, pre) = base.split_at(base.find('-').unwrap_or(base.len()));
            (format!("{core}.{revision}{pre}"), revision)
        }
        None => (cargo.to_owned(), 0),
    };
    println!("cargo:rustc-env=CODEY_APP_VERSION={version}");
    build_computer_use::build();
    for path in [
        "../src",
        "../vite.overlay.config.ts",
        "../package.json",
        "../pnpm-lock.yaml",
        "icons/Codey.ico",
        "../scripts/build-overlay.mjs",
        "../scripts/build-output.mjs",
        "../public",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }

    // scripts/build.mjs 已经先运行过 build-overlay.mjs，再由 release 构建脚本
    // 重复执行一次 Vite 只会白花几秒；调用方设置该变量表示产物已就绪。
    // include_str! 会把 dist-overlay 下的文件登记进 dep-info，跳过时改动产物
    // 仍会触发重新编译。
    println!("cargo:rerun-if-env-changed=CODEY_SKIP_OVERLAY_BUILD");
    if std::env::var_os("CODEY_SKIP_OVERLAY_BUILD").is_some_and(|value| value == "1") {
        assert!(
            Path::new("../dist-overlay/codey-overlay.js").is_file(),
            "CODEY_SKIP_OVERLAY_BUILD=1 但 dist-overlay/codey-overlay.js 不存在，请先运行 pnpm run vite:build"
        );
    } else {
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        match Command::new(npm)
            .args(["run", "vite:build"])
            .current_dir(Path::new(".."))
            .status()
        {
            Err(error) => panic!(
                "无法运行 npm 构建 Codey 配置页：{error}。请先安装 Node.js，并在仓库根目录执行 pnpm install"
            ),
            Ok(status) if !status.success() => panic!(
                "Codey 配置页构建失败（退出码 {}）。请在仓库根目录执行 pnpm install 后重试",
                status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "未知".to_string())
            ),
            Ok(_) => {}
        }
    }

    #[cfg(windows)]
    embed_windows_icon(&version, _revision);
}

#[cfg(windows)]
fn embed_windows_icon(version: &str, revision: u16) {
    let mut resource = winres::WindowsResource::new();
    let number = [
        env!("CARGO_PKG_VERSION_MAJOR").parse::<u16>().unwrap(),
        env!("CARGO_PKG_VERSION_MINOR").parse::<u16>().unwrap(),
        env!("CARGO_PKG_VERSION_PATCH").parse::<u16>().unwrap(),
        revision,
    ]
    .into_iter()
    .fold(0u64, |n, part| (n << 16) | u64::from(part));
    resource
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .set_version_info(winres::VersionInfo::FILEVERSION, number)
        .set_version_info(winres::VersionInfo::PRODUCTVERSION, number);
    // 便携 SDK 未写入系统注册表时，沿用构建进程显式指定的 SDK 路径。
    if let (Ok(sdk), Ok(version)) = (
        std::env::var("WindowsSdkDir"),
        std::env::var("WindowsSDKVersion"),
    ) {
        let arch = if cfg!(target_arch = "x86_64") {
            "x64"
        } else {
            "x86"
        };
        let toolkit = Path::new(&sdk).join("bin").join(version).join(arch);
        resource.set_toolkit_path(toolkit.to_str().expect("Windows SDK 路径无法转换为 UTF-8"));
    }
    resource.set_icon("icons/Codey.ico").set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>"#,
    );
    resource.compile().expect("无法嵌入 Codey Windows 图标");
}
