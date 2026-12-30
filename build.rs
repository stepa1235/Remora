use resvg::{tiny_skia, usvg};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

// Encode the original vector at each size instead of scaling a single bitmap.
// The ICO directory points directly at PNG payloads, supported since Vista.
fn icon() -> Vec<u8> {
    let svg = usvg::Tree::from_data(
        include_bytes!("assets/remora.svg"),
        &usvg::Options::default(),
    )
    .expect("invalid Remora SVG");
    const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
    let mut ico = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut data = Vec::new();
    for size in SIZES {
        let scale = size as f32 / svg.size().width();
        let mut pixels = tiny_skia::Pixmap::new(size, size).unwrap();
        resvg::render(
            &svg,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixels.as_mut(),
        );
        let png = pixels.encode_png().expect("encoding Windows icon");
        let offset = 6 + 16 * SIZES.len() + data.len();
        // Width and height use zero to represent 256 in an ICO directory.
        ico.extend_from_slice(&[size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        data.extend_from_slice(&png);
    }
    ico.extend_from_slice(&data);
    ico
}

fn msvc_rc() -> PathBuf {
    // A standard Cargo shell may have the Windows SDK installed but no
    // Developer Command Prompt environment on PATH.
    if let Some(dir) = env::var_os("WindowsSdkVerBinPath") {
        let compiler = PathBuf::from(dir).join("x64/rc.exe");
        if compiler.is_file() {
            return compiler;
        }
    }
    if let Some(dir) = env::var_os("ProgramFiles(x86)") {
        let root = PathBuf::from(dir).join("Windows Kits/10/bin");
        let compiler = fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().join("x64/rc.exe"))
            .filter(|file| file.is_file())
            .max();
        if let Some(compiler) = compiler {
            return compiler;
        }
    }
    PathBuf::from("rc.exe")
}

fn compile(out: &Path) {
    let msvc = env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc";
    let (tool, args, object) = if msvc {
        // Our resource file supplies the complete process manifest at ID 1.
        println!("cargo:rustc-link-arg-bin=remora=/MANIFEST:NO");
        (
            msvc_rc(),
            vec!["/nologo", "/foremora.res", "remora.rc"],
            "remora.res",
        )
    } else {
        println!(
            "cargo:rustc-link-arg=-Wl,-Bstatic,--start-group,-lstdc++,-lwinpthread,-lgcc,-lgcc_eh,-lmingwex,-lmsvcrt,-lkernel32,--end-group,-Bdynamic"
        );
        let default = if cfg!(windows) {
            "windres"
        } else {
            "x86_64-w64-mingw32-windres"
        };
        let bin = env::var_os("WINDRES").unwrap_or_else(|| default.into());
        (
            PathBuf::from(bin),
            vec!["-O", "coff", "remora.rc", "remora.o"],
            "remora.o",
        )
    };
    let status = Command::new(&tool)
        .current_dir(out)
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", tool.display()));
    assert!(status.success(), "{} failed: {status}", tool.display());
    println!(
        "cargo:rustc-link-arg-bin=remora={}",
        out.join(object).display()
    );
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var_os("CARGO_FEATURE_SMOKE").is_none()
    {
        println!("cargo:rerun-if-changed=src/linux_capture/pipewire.c");
        let headers = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("libpipewire-0.3")
            .expect("install the PipeWire and SPA development headers");
        cc::Build::new()
            .file("src/linux_capture/pipewire.c")
            .includes(headers.include_paths)
            .flag("-std=gnu11")
            .flag("-fno-strict-aliasing")
            .compile("remora_pipewire");
    }
    println!("cargo:rerun-if-env-changed=WINDRES");
    for name in ["remora.svg", "remora.rc", "remora.manifest"] {
        println!("cargo:rerun-if-changed=assets/{name}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let version = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ".",
        env!("CARGO_PKG_VERSION_MINOR"),
        ".",
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let manifest = include_str!("assets/remora.manifest").replace("@VERSION@", version);
    let rc = include_str!("assets/remora.rc")
        .replace("@QUAD@", &format!("{},0", version.replace('.', ",")))
        .replace("@VERSION@", env!("CARGO_PKG_VERSION"));
    fs::write(out.join("remora.ico"), icon()).unwrap();
    fs::write(out.join("remora.manifest"), manifest).unwrap();
    fs::write(out.join("remora.rc"), rc).unwrap();
    compile(&out);
}
