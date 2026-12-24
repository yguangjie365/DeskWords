use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// 把 assets/DeskWords.ico 编译进 exe，并写入文件属性（产品名/版本）。
/// 找不到 Windows SDK 的 rc.exe 时只给出 warning，不阻断构建。
fn main() {
    println!("cargo:rerun-if-changed=assets/DeskWords.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon = manifest.join("assets").join("DeskWords.ico");
    if !icon.is_file() {
        println!("cargo:warning=icon asset missing: {}", icon.display());
        return;
    }
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; building without icon resource");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("deskwords.rc");
    let res_path = out_dir.join("deskwords.res");
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let mut parts = [0u32; 4];
    for (slot, part) in parts.iter_mut().zip(version.split('.')) {
        *slot = part.parse().unwrap_or(0);
    }
    let icon_literal = icon.display().to_string().replace('\\', "\\\\");
    let script = format!(
        "1 ICON \"{icon}\"\n\
1 VERSIONINFO\n\
FILEVERSION {a},{b},{c},{d}\n\
PRODUCTVERSION {a},{b},{c},{d}\n\
BEGIN\n\
  BLOCK \"StringFileInfo\"\n\
  BEGIN\n\
    BLOCK \"040904B0\"\n\
    BEGIN\n\
      VALUE \"FileDescription\", \"DeskWords desktop vocabulary card\"\n\
      VALUE \"ProductName\", \"DeskWords\"\n\
      VALUE \"FileVersion\", \"{version}\"\n\
      VALUE \"ProductVersion\", \"{version}\"\n\
      VALUE \"OriginalFilename\", \"DeskWords.exe\"\n\
      VALUE \"LegalCopyright\", \"MIT License\"\n\
    END\n\
  END\n\
  BLOCK \"VarFileInfo\"\n\
  BEGIN\n\
    VALUE \"Translation\", 0x409, 1200\n\
  END\n\
END\n",
        icon = icon_literal,
        a = parts[0],
        b = parts[1],
        c = parts[2],
        d = parts[3],
        version = version
    );
    if let Err(err) = fs::write(&rc_path, script) {
        println!("cargo:warning=failed to write resource script: {err}");
        return;
    }
    match Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
    {
        Ok(status) if status.success() => {
            println!("cargo:rustc-link-arg={}", res_path.display());
        }
        Ok(status) => println!("cargo:warning=rc.exe failed with {status}"),
        Err(err) => println!("cargo:warning=failed to run rc.exe: {err}"),
    }
}

/// 依次尝试 `RC` 环境变量、Windows Kits 10/11、PATH 中的 rc.exe。
fn find_rc() -> Option<PathBuf> {
    if let Ok(path) = env::var("RC") {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for key in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Ok(root) = env::var(key) else {
            continue;
        };
        let bin = PathBuf::from(root)
            .join("Windows Kits")
            .join("10")
            .join("bin");
        let Ok(entries) = fs::read_dir(&bin) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
        for version in versions.into_iter().rev() {
            let candidate = version.join("x64").join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(paths) = env::var("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
