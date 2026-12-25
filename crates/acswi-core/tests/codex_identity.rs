//! The bundled Codex definition notices a sign-in acswi did not do, and keeps the other
//! account's saved login intact. Everything is made up and lives in a temporary folder.

use std::fs;
use std::path::PathBuf;

use acswi_core::engine::{Acswi, Actor, AddStep, SwitchOptions};
use acswi_core::paths::Paths;
use acswi_core::Code;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

const TEAM: &str = "11111111-aaaa-bbbb-cccc-000000000000";
const PERSONAL: &str = "22222222-aaaa-bbbb-cccc-000000000000";

/// `auth.json` as Codex writes it for a ChatGPT sign-in; `refresh` tells copies apart.
fn chatgpt(email: &str, workspace: &str, refresh: &str) -> String {
    let claims = serde_json::json!({
        "email": email,
        "https://api.openai.com/auth": { "chatgpt_account_id": workspace },
    });
    let id_token = format!("eyJhbGciOiJub25lIn0.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
    serde_json::json!({
        "OPENAI_API_KEY": null,
        "tokens": { "id_token": id_token, "access_token": "secret-access", "refresh_token": refresh, "account_id": workspace },
    })
    .to_string()
}

fn api_key(key: &str) -> String {
    serde_json::json!({ "OPENAI_API_KEY": key }).to_string()
}

struct Codex {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    auth: PathBuf,
    acswi: Acswi,
}

impl Codex {
    /// `defs/codex.toml`, pointed at a temporary folder and cut off from the real Codex.
    fn new() -> Codex {
        // Tests use a key file, never the desktop keyring of whoever runs them.
        std::env::set_var("ACSWI_NO_KEYRING", "1");
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("acswi");
        let auth = tmp.path().join("codex").join("auth.json");
        fs::create_dir_all(home.join("apps")).unwrap();
        fs::create_dir_all(auth.parent().unwrap()).unwrap();

        let mut def: toml::Table = include_str!("../../../defs/codex.toml").parse().unwrap();
        for key in ["os", "detect", "processes"] {
            def.remove(key);
        }
        let login = if cfg!(windows) { vec!["cmd", "/c", "exit", "0"] } else { vec!["true"] };
        def.insert("login".into(), login.into());
        let real = "~/.codex/auth.json";
        let temp = auth.to_string_lossy().replace('\\', "/");
        assert_eq!(def["identity"]["file"].as_str(), Some(real));
        assert_eq!(def["state"][0]["path"].as_str(), Some(real));
        def["identity"]["file"] = temp.clone().into();
        def["state"][0]["path"] = temp.into();
        fs::write(home.join("apps").join("codex.toml"), def.to_string()).unwrap();

        let acswi = Acswi::with_paths(Paths { root: home.clone(), user_defs: home.join("apps") }).unwrap();
        assert!(acswi.defs.errors.is_empty(), "{:?}", acswi.defs.errors);
        assert!(acswi.def("codex").unwrap().processes.is_empty(), "must never look at the real Codex");
        Codex { _tmp: tmp, home, auth, acswi }
    }

    fn sign_in(&self, auth: &str) {
        fs::write(&self.auth, auth).unwrap();
    }

    fn live(&self) -> String {
        fs::read_to_string(&self.auth).unwrap()
    }

    fn save(&self, profile: &str) -> Result<(), Code> {
        self.acswi.save("codex", profile, Actor::Cli).map_err(|e| e.code)
    }

    fn switch(&self, profile: &str) -> Result<(), Code> {
        self.acswi.switch("codex", profile, &SwitchOptions::default()).map(drop).map_err(|e| {
            assert!(!e.message.contains("secret") && !e.message.contains("eyJ"), "{}", e.message);
            e.code
        })
    }

    fn add(&self, profile: &str, auth: &str) {
        let opts = SwitchOptions::default();
        assert!(matches!(self.acswi.add_begin("codex", profile, &opts).unwrap(), AddStep::RunLogin { .. }));
        self.sign_in(auth);
        self.acswi.add_finish("codex", &opts).unwrap();
    }

    fn active(&self) -> Option<String> {
        self.acswi.overview(Some("codex")).unwrap().remove(0).active
    }

    fn identity(&self, profile: &str) -> Option<String> {
        let view = self.acswi.overview(Some("codex")).unwrap().remove(0);
        view.profiles.into_iter().find(|p| p.name == profile).unwrap().identity
    }
}

#[test]
fn a_new_account_signed_in_outside_acswi_overwrites_nothing() {
    let codex = Codex::new();
    let alice = chatgpt("alice@example.com", TEAM, "secret-alice");
    let carol = chatgpt("carol@example.com", PERSONAL, "secret-carol");
    codex.sign_in(&alice);
    codex.save("third").unwrap();
    assert_eq!(codex.identity("third").as_deref(), Some("alice@example.com #11111111"));
    codex.add("work", &carol);
    codex.switch("third").unwrap();

    // `codex login` to a new account, without acswi.
    let bob = chatgpt("bob@example.com", PERSONAL, "secret-bob");
    codex.sign_in(&bob);
    let status = codex.acswi.status("codex").unwrap();
    assert!(!status.in_sync);
    assert_eq!(codex.switch("work"), Err(Code::IdentityMismatch));
    assert_eq!(codex.acswi.add_begin("codex", "new", &SwitchOptions::default()).unwrap_err().code, Code::IdentityMismatch);
    assert_eq!(codex.acswi.refresh("codex").unwrap_err().code, Code::IdentityMismatch);
    assert_eq!(codex.save("third"), Err(Code::IdentityMismatch));
    assert_eq!(codex.save("work"), Err(Code::ProfileExists), "work holds another account");
    assert_eq!(codex.live(), bob);

    // The way out: give the new account its own name. Both saved logins are still there.
    codex.save("second").unwrap();
    assert_eq!(codex.active().as_deref(), Some("second"));
    codex.switch("third").unwrap();
    assert_eq!(codex.live(), alice);
    codex.switch("work").unwrap();
    assert_eq!(codex.live(), carol);
    codex.switch("second").unwrap();
    assert_eq!(codex.live(), bob);

    // Nothing readable holds a token.
    for file in ["state.json", "audit.log"] {
        let text = fs::read_to_string(codex.home.join(file)).unwrap();
        assert!(!text.contains("secret") && !text.contains("eyJ"), "{file}");
    }
}

#[test]
fn same_account_is_saved_and_a_known_one_can_be_taken_over_again() {
    let codex = Codex::new();
    codex.sign_in(&chatgpt("alice@example.com", TEAM, "secret-a1"));
    codex.save("alice").unwrap();
    codex.add("bob", &chatgpt("bob@example.com", PERSONAL, "secret-b1"));

    // A rotated token is the same account.
    let b2 = chatgpt("bob@example.com", PERSONAL, "secret-b2");
    codex.sign_in(&b2);
    assert_eq!(codex.save("copy"), Err(Code::ProfileExists), "one account, one profile");
    codex.acswi.refresh("codex").unwrap();
    codex.switch("alice").unwrap();
    codex.switch("bob").unwrap();
    assert_eq!(codex.live(), b2);

    // Signed in to alice again outside acswi: `save alice` takes that sign-in over.
    let a2 = chatgpt("alice@example.com", TEAM, "secret-a2");
    codex.sign_in(&a2);
    codex.save("alice").unwrap();
    codex.switch("bob").unwrap();
    assert_eq!(codex.live(), b2);
    codex.switch("alice").unwrap();
    assert_eq!(codex.live(), a2);
}

#[test]
fn another_workspace_or_an_api_key_is_another_account() {
    let codex = Codex::new();
    let team = chatgpt("alice@example.com", TEAM, "secret-team");
    codex.sign_in(&team);
    codex.save("team").unwrap();
    codex.add("key", &api_key("secret-key-1"));

    // The API key profile names nobody, but a ChatGPT sign-in is still not it.
    codex.sign_in(&chatgpt("alice@example.com", PERSONAL, "secret-personal"));
    assert_eq!(codex.switch("team"), Err(Code::IdentityMismatch));
    codex.sign_in(&api_key("secret-key-1"));
    codex.switch("team").unwrap();

    // Same e-mail, other workspace.
    codex.sign_in(&chatgpt("alice@example.com", PERSONAL, "secret-personal"));
    assert_eq!(codex.switch("key"), Err(Code::IdentityMismatch));
    codex.sign_in(&api_key("secret-key-2"));
    assert_eq!(codex.switch("key"), Err(Code::IdentityMismatch));
    codex.sign_in(&team);
    codex.switch("key").unwrap();
    codex.switch("team").unwrap();
    assert_eq!(codex.live(), team);
}

#[test]
fn profiles_saved_before_codex_had_an_identity_are_protected() {
    let codex = Codex::new();
    let alice = chatgpt("alice@example.com", TEAM, "secret-alice");
    codex.sign_in(&alice);
    codex.save("third").unwrap();
    codex.add("work", &chatgpt("carol@example.com", PERSONAL, "secret-carol"));
    codex.switch("third").unwrap();

    // What acswi 0.2 left in state.json: no identity on any profile.
    let path = codex.home.join("state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for p in state["apps"]["codex"]["profiles"].as_object_mut().unwrap().values_mut() {
        p.as_object_mut().unwrap().remove("identity");
    }
    fs::write(&path, state.to_string()).unwrap();
    assert_eq!(codex.identity("third"), None);

    codex.sign_in(&chatgpt("bob@example.com", PERSONAL, "secret-bob"));
    assert!(!codex.acswi.status("codex").unwrap().in_sync);
    assert_eq!(codex.switch("work"), Err(Code::IdentityMismatch));
    codex.save("second").unwrap();
    codex.switch("third").unwrap();
    assert_eq!(codex.live(), alice);
}

#[test]
fn signing_out_inside_codex_keeps_the_saved_login() {
    let codex = Codex::new();
    let alice = chatgpt("alice@example.com", TEAM, "secret-alice");
    let bob = chatgpt("bob@example.com", PERSONAL, "secret-bob");
    codex.sign_in(&alice);
    codex.save("a").unwrap();
    codex.add("b", &bob);

    // `codex logout`: nothing is there to save over b's login.
    fs::remove_file(&codex.auth).unwrap();
    assert_eq!(codex.acswi.refresh("codex").unwrap(), None);
    codex.switch("a").unwrap();
    assert_eq!(codex.live(), alice);
    codex.switch("b").unwrap();
    assert_eq!(codex.live(), bob);
    assert_eq!(codex.identity("b").as_deref(), Some("bob@example.com #22222222"));

    // Adding an account while signed out goes through the same save.
    fs::remove_file(&codex.auth).unwrap();
    let opts = SwitchOptions::default();
    codex.acswi.add_begin("codex", "c", &opts).unwrap();
    assert_eq!(codex.acswi.add_cancel("codex", &opts).unwrap().as_deref(), Some("b"));
    assert_eq!(codex.live(), bob);
}
