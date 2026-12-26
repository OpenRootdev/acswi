//! Exercise the bundled rules with isolated paths, no processes or launch commands.
use acswi_core::{paths::Paths, Acswi, Actor, Code, SwitchOptions};
use std::{fs, path::Path};

fn cursor(dir: &Path, email: &str) {
    fs::create_dir_all(dir).unwrap();
    let db = rusqlite::Connection::open(dir.join("state.vscdb")).unwrap();
    db.execute_batch("CREATE TABLE IF NOT EXISTS ItemTable(key TEXT PRIMARY KEY, value BLOB)")
        .unwrap();
    db.execute(
        "REPLACE INTO ItemTable VALUES ('cursorAuth/cachedEmail', ?)",
        [email],
    )
    .unwrap();
}

fn frame(data: &[u8]) -> Vec<u8> {
    let mut record = vec![1];
    record.extend(data);
    let crc = crc32c::crc32c(&record)
        .rotate_left(17)
        .wrapping_add(0xa282ead8);
    let mut bytes = crc.to_le_bytes().to_vec();
    bytes.extend((data.len() as u16).to_le_bytes());
    bytes.extend(record);
    bytes
}

fn discord(dir: &Path, id: &str) {
    let db = dir.join("leveldb");
    fs::create_dir_all(&db).unwrap();
    fs::write(db.join("CURRENT"), "MANIFEST-000002\n").unwrap();
    fs::write(db.join("MANIFEST-000002"), frame(&[2, 3])).unwrap();
    let key = b"_https://discord.com\0\x01user_id_cache";
    let mut data = vec![];
    for (seq, user) in [(7u64, "999999999999999999"), (8, id)] {
        let mut batch = seq.to_le_bytes().to_vec();
        batch.extend(1u32.to_le_bytes());
        batch.extend([u8::from(!user.is_empty()), key.len() as u8]);
        batch.extend(key);
        if !user.is_empty() {
            let value = format!("\x01\"{user}\"");
            batch.push(value.len() as u8);
            batch.extend(value.as_bytes());
        }
        data.extend(frame(&batch));
    }
    fs::write(db.join("000003.log"), data).unwrap();
}

#[test]
fn cursor_protects_saved_profile() {
    exercise(
        "cursor",
        include_str!("../../../defs/cursor.toml"),
        cursor,
        "alice@example.org",
        "bob@example.org",
    );
}

#[test]
fn discord_protects_saved_profile() {
    exercise(
        "discord",
        include_str!("../../../defs/discord.toml"),
        discord,
        "111111111111111111",
        "222222222222222222",
    );
}

fn exercise(app: &str, text: &str, write: fn(&Path, &str), a: &str, b: &str) {
    std::env::set_var("ACSWI_NO_KEYRING", "1");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("live");
    let paths = Paths {
        root: tmp.path().join("home"),
        user_defs: tmp.path().join("apps"),
    };
    let mut def: toml::Table = text.parse().unwrap();
    for field in ["os", "processes", "launch", "detect"] {
        def.remove(field);
    }
    let original = def["state"][0]["path"].as_str().unwrap().to_string();
    let file = def["identity"]["file"]
        .as_str()
        .unwrap()
        .strip_prefix(&original)
        .unwrap()
        .replace('\\', "/");
    def["identity"]["file"] = format!("{}{file}", dir.display()).into();
    def["state"].as_array_mut().unwrap().truncate(1);
    def["state"][0]["path"] = dir.to_string_lossy().to_string().into();
    fs::create_dir_all(&paths.user_defs).unwrap();
    fs::write(paths.user_defs.join(format!("{app}.toml")), def.to_string()).unwrap();
    let engine = Acswi::with_paths(paths.clone()).unwrap();
    let definition = engine.def(app).unwrap();
    assert!(definition.processes.is_empty() && definition.launch.is_empty());
    assert_eq!(
        definition.identity.as_ref().unwrap().file.as_ref().unwrap(),
        &format!("{}{file}", dir.display())
    );
    let save = |name| engine.save(app, name, Actor::Cli);
    write(&dir, a);
    save("first").unwrap();
    assert_eq!(
        engine.status(app).unwrap().expected_identity.as_deref(),
        Some(a)
    );
    let vault = paths.vault_blob(app, "first");
    let before = fs::read(&vault).unwrap();
    write(&dir, b);
    assert_eq!(save("first").unwrap_err().code, Code::IdentityMismatch);
    assert_eq!(
        engine.refresh(app).unwrap_err().code,
        Code::IdentityMismatch
    );
    assert_eq!(fs::read(&vault).unwrap(), before);
    save("second").unwrap();
    let second = paths.vault_blob(app, "second");
    let saved = fs::read(&second).unwrap();
    write(&dir, "");
    assert_eq!(save("second").unwrap_err().code, Code::IdentityMismatch);
    let err = save("third").unwrap_err();
    assert_eq!(err.code, Code::IdentityMismatch);
    assert!(err.message.contains("quit"));
    let opts = SwitchOptions {
        force: true,
        ..Default::default()
    };
    assert_eq!(
        engine.switch(app, "first", &opts).unwrap_err().code,
        Code::IdentityMismatch
    );
    assert_eq!(fs::read(second).unwrap(), saved);
    assert!(dir.is_dir());
    assert_eq!(
        engine.status(app).unwrap().expected_identity.as_deref(),
        Some(b)
    );
    write(&dir, b);
    engine.refresh(app).unwrap();

    // Simulate a previously parked first profile and exercise both folder moves.
    let pdir = paths.profile_dir(app, "first");
    let store = acswi_core::items::MoveStore { profile_dir: &pdir };
    let slot = store.slot(&definition.state[0]);
    write(&slot, a);
    // 0.2 had no recorded owner for either moved folder.
    let mut state = acswi_core::state::State::load(&paths.state_file()).unwrap();
    for p in state.app_mut(app).profiles.values_mut() {
        p.identity = None;
    }
    state.save(&paths.state_file()).unwrap();
    let opts = SwitchOptions::default();
    assert_eq!(
        engine
            .switch(app, "first", &opts)
            .unwrap()
            .identity
            .as_deref(),
        Some(a)
    );
    write(&dir, b);
    assert_eq!(
        engine.switch(app, "second", &opts).unwrap_err().code,
        Code::IdentityMismatch
    );
    write(&dir, a);
    assert_eq!(
        engine
            .switch(app, "second", &opts)
            .unwrap()
            .identity
            .as_deref(),
        Some(b)
    );
}

// Single-entry LevelDB table with an index, restart offsets and checksums.
fn table() -> Vec<u8> {
    fn block(file: &mut Vec<u8>, key: &[u8], value: &[u8]) -> [u8; 2] {
        let start = file.len();
        if !key.is_empty() {
            file.extend([0, key.len() as u8, value.len() as u8]);
            file.extend(key);
            file.extend(value);
        }
        file.extend([0, 0, 0, 0, 1, 0, 0, 0]);
        let len = file.len() - start;
        file.push(0);
        let crc = crc32c::crc32c(&file[start..])
            .rotate_left(17)
            .wrapping_add(0xa282ead8);
        file.extend(crc.to_le_bytes());
        [start as u8, len as u8]
    }
    let mut file = vec![];
    let mut key = b"_https://discord.com\0\x01user_id_cache".to_vec();
    key.extend((1u64 | (6 << 8)).to_le_bytes());
    let handle = block(&mut file, &key, b"\x01\"111111111111111111\"");
    let meta = block(&mut file, &[], &[]);
    let index = block(&mut file, &key, &handle);
    file.extend(meta);
    file.extend(index);
    file.resize(file.len() + 36, 0);
    file.extend(0xdb4775248b80fb57u64.to_le_bytes());
    file
}

#[test]
fn discord_merges_tables_and_logs_and_refuses_damage() {
    use acswi_core::{
        def::{DesktopIdentity, IdentitySpec},
        native,
    };
    use integer_encoding::VarInt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("leveldb");
    let spec = IdentitySpec {
        desktop: Some(DesktopIdentity::DiscordUser),
        file: Some(dir.to_string_lossy().into()),
        ..Default::default()
    };
    let read = || native::identity(&spec).unwrap();
    discord(tmp.path(), "222222222222222222");
    let table = table();
    let mut edit = vec![2, 3, 7, 0, 4];
    edit.extend(table.len().encode_var_vec());
    edit.extend([0, 0]);
    fs::write(dir.join("MANIFEST-000002"), frame(&edit)).unwrap();
    assert_eq!(read(), None);
    fs::write(dir.join("000004.ldb"), table).unwrap();
    assert_eq!(read().as_deref(), Some("222222222222222222"));
    fs::write(dir.join("000003.log"), []).unwrap();
    assert_eq!(read().as_deref(), Some("111111111111111111"));
    fs::write(dir.join("000003.log"), b"damaged").unwrap();
    assert_eq!(read(), None);
}
