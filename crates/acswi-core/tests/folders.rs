#![cfg(any(windows, target_os = "linux"))]

use acswi_core::{paths::Paths, Acswi, Actor, Code, SwitchOptions};
use std::{fs, path::PathBuf, process::Command, time::Duration};

#[test]
fn desktop_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let exe = base.join(format!("fake desktop{}", std::env::consts::EXE_SUFFIX));
    let src = base.join("fake.rs");
    fs::write(&src, r#"
        #![cfg_attr(windows, windows_subsystem="windows")]
        fn main() {
            let base = std::env::current_exe().unwrap();
            let args = std::env::args().skip(1).collect::<Vec<_>>();
            assert!(args.len() <= 1);
            let dir = args.first().map(|a| a.strip_prefix("--user-data-dir=").unwrap()).unwrap_or("normal");
            std::fs::write(base.with_extension("seen"), dir).unwrap();
            for _ in 0..600 {
                if base.with_extension("stop").exists() { return; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    "#).unwrap();
    let mut compiler = Command::new("rustc");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        compiler.creation_flags(0x0800_0000);
    }
    assert!(compiler
        .current_dir(base)
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap()
        .success());
    let paths = Paths {
        root: base.join("home with spaces"),
        user_defs: base.join("defs"),
    };
    fs::create_dir(&paths.user_defs).unwrap();
    let config = format!(
        "id='fake'\nname='Fake'\nstrategy='user_data_dir'\ndetect=['{}','{}']\nprocesses=['{}']",
        base.join("missing").display(),
        exe.display(),
        exe.display()
    );
    fs::write(paths.user_defs.join("fake.toml"), config).unwrap();
    let engine = Acswi::with_paths(paths).unwrap();
    assert_eq!(
        engine.def("fake").unwrap().processes,
        [exe.to_str().unwrap()]
    );
    let seen = || {
        for _ in 0..100 {
            if let Ok(value) = fs::read_to_string(exe.with_extension("seen")) {
                if !value.is_empty() {
                    fs::remove_file(exe.with_extension("seen")).unwrap();
                    return value;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("fake app did not launch");
    };
    let opts = SwitchOptions::default();
    let close = SwitchOptions {
        close: true,
        relaunch: true,
        ..opts.clone()
    };
    engine.add_begin("fake", "home", &opts).unwrap();
    assert_eq!(seen(), "normal");
    // Same executable, unrelated data folder. It must survive every close pass.
    let mut other = Command::new(&exe)
        .arg("--user-data-dir=outside acswi")
        .spawn()
        .unwrap();
    assert_eq!(seen(), "outside acswi");
    engine.rename("fake", "home", "personal").unwrap();
    assert_eq!(
        engine.add_begin("fake", "work", &opts).unwrap_err().code,
        Code::AppRunning
    );
    engine.add_begin("fake", "work", &close).unwrap();
    let dir = PathBuf::from(seen());
    assert!(dir.is_dir() && dir.starts_with(base));
    engine.rename("fake", "work", "business").unwrap();
    let view = engine.overview(Some("fake")).unwrap().pop().unwrap();
    assert!(view.running && view.profiles.len() == 2);
    assert!(view
        .profiles
        .iter()
        .any(|p| p.normal_folder && p.name == "personal"));
    assert_eq!(
        engine.switch("fake", "personal", &opts).unwrap_err().code,
        Code::AppRunning
    );
    engine.switch("fake", "personal", &close).unwrap();
    assert_eq!(seen(), "normal");
    engine.switch("fake", "business", &close).unwrap();
    assert_eq!(PathBuf::from(seen()), dir);
    engine.remove("fake", "personal", Actor::Cli).unwrap();
    assert!(other.try_wait().unwrap().is_none());
    fs::write(exe.with_extension("stop"), []).unwrap();
    assert!(other.wait().unwrap().success());
    for _ in 0..100 {
        if !engine.overview(Some("fake")).unwrap()[0].running {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    engine.add_begin("fake", "original", &opts).unwrap();
    assert_eq!(seen(), "normal");
    engine.remove("fake", "business", Actor::Cli).unwrap();
    assert!(!dir.exists());
}
