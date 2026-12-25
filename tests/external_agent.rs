use std::fs;
use std::process::Command;

use maki_agent::session::StoredSession;
use maki_storage::StateDir;
use maki_storage::model::{persist_model, read_model};
use maki_storage::sessions::SessionClaim;
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use test_case::test_case;

const COMPLETED_ANSWER: &[u8] = b"accepted hello\n";
const SPEC: &str = "@global/init.lua/fake";
const NATIVE: &str = "openai/gpt-4.1-mini";
const NATIVE_ID: &str = "gpt-4.1-mini";
const OTHER_NATIVE: &str = "openai/gpt-5";
const OTHER_ID: &str = "gpt-5";
const CLI_DEFAULT: &str = "default_model = 'local-cli/fast'";
const NATIVE_DEFAULT: &str = "default_model = 'openai/gpt-5'";
const NO_PROVIDER: &str = "no provider available";
const MODEL_UNAVAILABLE: &str = "is unavailable. Run `maki models`";
const MODEL_BLOCKED: &str = "Model policy blocks CLI model";
const EXCLUDED_RESUME: &str = "default_model = 'local-cli/fast', excluded_models = { 'openai/*' }";
const DRIVER: &str = r#"
maki.agent.register({
  selectable = true, name = "fake", display_name = "Offline", profiles = {"read"},
  model_alias = "local-cli/fast",
  open = function(ctx, opts)
    assert(ctx.trusted and opts.profile == "read")
    return {
      prompt = function(self, turn, text)
        turn:emit({kind="text", delta="provisional"})
        assert(turn:ask({id="unannounced"}) == "cancelled")
        return {status="completed", text="accepted " .. text}
      end,
      close = function() return true end,
      cancel = function() return true end,
    }
  end,
})
"#;

fn fixture(init: &str) -> TempDir {
    let root = tempdir().unwrap();
    let config = root.path().join("maki");
    fs::create_dir(&config).unwrap();
    fs::create_dir(root.path().join("repo")).unwrap();
    fs::write(config.join("plugin.toml"), "[permissions]\nrun = true\n").unwrap();
    fs::write(config.join("init.lua"), init).unwrap();
    root
}

fn project_config(root: &TempDir, options: &str) {
    let dir = root.path().join("repo/.maki");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("init.lua"), format!("maki.setup({{{options}}})")).unwrap();
}

fn maki(root: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_maki"));
    command
        .env_clear()
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .current_dir(root.path().join("repo"));
    command
}

#[test_case(&["--print"]; "print")]
#[test_case(&[]; "interactive")]
fn unlisted_alias_names_the_requested_model(flags: &[&str]) {
    const UNKNOWN: &str = "local-cli/typo";
    let root = fixture(DRIVER);
    let output = maki(&root)
        .args(flags)
        .args(["--trust", "-m", UNKNOWN, "hello"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains(UNKNOWN) && error.contains(MODEL_UNAVAILABLE),
        "{error}"
    );
}

#[test_case(&["--trust"], true; "trusted")]
#[test_case(&[], false; "untrusted")]
#[test_case(&["--trust","--model","unknown/missing"], false; "model_conflict")]
#[test_case(&["--trust","--max-turns","1"], false; "turn_limit")]
#[test_case(&["--trust","--output-format","json"], false; "unsupported_output")]
#[test_case(&["--trust","--agent-profile","code"], false; "unavailable_code")]
#[test_case(&["--trust","-m",SPEC], true; "registered_owner")]
#[test_case(&["--trust","-m","local-cli/fast"], true; "model_alias")]
#[test_case(&["--trust","-m","local-cli/fast","--agent-profile","code"], false; "alias_no_print_edits")]
#[test_case(&["-m","local-cli/fast"], false; "alias_requires_trust")]
#[test_case(&["--trust","-m",SPEC,"--agent-profile","read"], true; "owner_read")]
#[test_case(&["--trust","-m",SPEC,"--agent-profile","code"], false; "no_headless_edits")]
#[test_case(&["--trust","-m","@another/fake"], false; "wrong_owner")]
#[test_case(&["--trust","-m","@global/init.lua/native"], false; "reserved_name")]
fn external_print(flags: &[&str], accepted: bool) {
    let root = fixture(DRIVER);
    let mut command = maki(&root);
    if !flags.contains(&"-m") {
        command.args(["--agent", "fake"]);
    }
    let output = command
        .args(["--print", "hello"])
        .args(flags)
        .output()
        .unwrap();
    assert_eq!(
        output.status.success(),
        accepted,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, if accepted { COMPLETED_ANSWER } else { b"" });
}

#[test]
fn print_keeps_the_answer_when_shutdown_is_unconfirmed() {
    let root = fixture(&DRIVER.replace(
        "close = function() return true",
        "close = function() return false",
    ));
    let output = maki(&root)
        .args(["--trust", "-m", SPEC, "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        COMPLETED_ANSWER,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test_case(&["-m", SPEC]; "canonical")]
#[test_case(&["-m", "local-cli/fast"]; "alias")]
#[test_case(&["--agent", "fake"]; "legacy")]
#[test_case(&[]; "saved")]
fn external_startup_loads_native_credentials_without_inheriting_them(flags: &[&str]) {
    let init = r#"
assert(maki.uv.os_getenv("GLOBAL_KEY") == "global")
assert(maki.uv.os_getenv("PROJECT_KEY") == "project")
assert(not maki.uv.os_getenv("GLOBAL_KEY", true))
assert(not maki.uv.os_getenv("PROJECT_KEY", true))
"#;
    let root = fixture(&format!("{init}{DRIVER}"));
    let config = root.path().join("maki");
    fs::write(
        config.join("plugin.toml"),
        "[permissions]\nrun = true\nenv = true\n",
    )
    .unwrap();
    fs::write(config.join(".env"), "GLOBAL_KEY=global\n").unwrap();
    if flags.is_empty() {
        fs::write(config.join("model"), SPEC).unwrap();
    }
    let project = root.path().join("repo/.maki");
    fs::create_dir(&project).unwrap();
    fs::write(project.join(".env"), "PROJECT_KEY=project\n").unwrap();
    let output = maki(&root)
        .env("XDG_STATE_HOME", root.path())
        .args(["--trust", "--print", "hello"])
        .args(flags)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"accepted hello\n");
}

#[test_case(SPEC, true; "registered")]
#[test_case("@global/init.lua/gone", false; "missing")]
#[test_case("@other/fake", false; "wrong_owner")]
#[test_case("local-cli/fast", true; "alias")]
fn saved_external_model(spec: &str, available: bool) {
    check_default(spec, available, Some(spec), &[]);
}

#[test_case(SPEC, true; "registered")]
#[test_case("@global/init.lua/gone", false; "missing")]
#[test_case("local-cli/fast", true; "alias")]
fn configured_external_model(spec: &str, available: bool) {
    check_default(spec, available, None, &[]);
}

#[test_case(true ; "saved")]
#[test_case(false ; "configured")]
fn empty_continue_uses_external_default(saved: bool) {
    check_default(SPEC, true, saved.then_some(SPEC), &["-c"]);
}

#[test]
fn unavailable_native_selection_uses_external_default() {
    check_default(SPEC, true, Some("anthropic/claude-sonnet-4-5"), &[]);
}

#[test_case(CLI_DEFAULT, None, &["-c"], true, Some(NATIVE_ID); "cli_default")]
#[test_case(CLI_DEFAULT, Some(SPEC), &["-c"], true, Some(NATIVE_ID); "cli_pick_and_default")]
#[test_case("", Some(SPEC), &["-c"], true, Some(NATIVE_ID); "cli_pick_only")]
#[test_case(CLI_DEFAULT, Some(OTHER_NATIVE), &["-c"], true, Some(OTHER_ID); "native_pick")]
#[test_case(CLI_DEFAULT, Some(OTHER_NATIVE), &[], true, Some(OTHER_ID); "fresh_native_pick")]
#[test_case(NATIVE_DEFAULT, Some(SPEC), &["-c"], true, Some(OTHER_ID); "native_default")]
#[test_case(CLI_DEFAULT, Some(SPEC), &["-c", "-m", OTHER_NATIVE], true, Some(OTHER_ID); "explicit_native")]
#[test_case(CLI_DEFAULT, None, &["-c"], false, None; "missing_credentials")]
#[test_case(EXCLUDED_RESUME, None, &["-c"], true, None; "excluded_session")]
fn native_startup_with_cli_choices(
    provider: &str,
    saved: Option<&str>,
    flags: &[&str],
    authenticated: bool,
    expected: Option<&str>,
) {
    let root = fixture(&format!(
        "{DRIVER}\nmaki.setup({{ trust = {{ paths = {{ '**' }} }}, provider = {{ {provider} }} }})"
    ));
    let storage = StateDir::from_path(root.path().join("maki"));
    let cwd = root.path().join("repo");
    if flags.contains(&"-c") {
        let mut session = StoredSession::new(NATIVE, &cwd.to_string_lossy());
        session
            .save(
                &SessionClaim::acquire(session.id, &storage).unwrap(),
                &storage,
            )
            .unwrap();
    }
    if let Some(spec) = saved {
        persist_model(&storage, spec);
    }
    if authenticated {
        let project = cwd.join(".maki");
        fs::create_dir(&project).unwrap();
        fs::write(project.join(".env"), "OPENAI_API_KEY=fixture\n").unwrap();
    }
    let output = maki(&root)
        .env("XDG_STATE_HOME", root.path())
        .args(["-p", "--input-format", "stream-json"])
        .args(flags)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), expected.is_some(), "{error}");
    if let Some(model) = expected {
        let init: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(init["model"], model);
    } else {
        assert!(output.stdout.is_empty());
        assert!(error.contains(NO_PROVIDER), "{error}");
    }
    assert_eq!(read_model(&storage).as_deref(), saved);
}

fn check_default(spec: &str, available: bool, saved: Option<&str>, flags: &[&str]) {
    let init = if saved == Some(spec) {
        DRIVER.to_owned()
    } else {
        format!("{DRIVER}\nmaki.setup({{ provider = {{ default_model = {spec:?} }} }})")
    };
    let root = fixture(&init);
    let model_file = root.path().join("maki/model");
    if let Some(model) = saved {
        fs::write(&model_file, model).unwrap();
    }
    let launch = || {
        let mut command = maki(&root);
        command
            .env("XDG_STATE_HOME", root.path())
            .args(["--trust", "--print"]);
        command
    };
    if available && flags.is_empty() {
        let sdk = launch()
            .args(["--input-format", "stream-json"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&sdk.stderr);
        assert!(
            !sdk.status.success() && error.contains("--input-format"),
            "{error}"
        );
    }
    let output = launch().arg("hello").args(flags).output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), available, "{error}");
    if available {
        assert_eq!(output.stdout, b"accepted hello\n");
    } else {
        assert!(output.stdout.is_empty());
        assert!(
            error.contains(spec) && error.contains(MODEL_UNAVAILABLE),
            "{error}"
        );
    }
    if let Some(model) = saved {
        assert_eq!(fs::read_to_string(model_file).unwrap(), model);
    } else {
        assert!(!model_file.exists());
    }
}

#[test_case(SPEC; "explicit_owner")]
#[test_case("local-cli/fast"; "alias")]
fn project_cannot_route_prompts_to_a_global_agent(spec: &str) {
    let root = fixture(DRIVER);
    project_config(&root, &format!("provider = {{ default_model = {spec:?} }}"));
    let output = maki(&root)
        .args(["--trust", "--print", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Only global init.lua"), "{error}");
    let explicit = maki(&root)
        .args(["--trust", "-m", SPEC, "--print", "hello"])
        .output()
        .unwrap();
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(explicit.stdout, b"accepted hello\n");
    assert!(String::from_utf8_lossy(&explicit.stderr).contains("Only global init.lua"));
}

#[test_case("provider = { allowed_models = { 'openai/*' } }", "", false, SPEC ; "project_policy")]
#[test_case("provider = { allowed_models = { 'openai/*' } }", "", false, "local-cli/fast" ; "blocked_alias")]
#[test_case("provider = { excluded_models = { '@*' } }", "", true, SPEC ; "saved_external")]
#[test_case("provider = { excluded_models = { '@*' } }", "", true, "local-cli/fast" ; "blocked_saved_alias")]
#[test_case("provider = { allowed_models = {} }", "provider = { allowed_models = { 'openai/*' } }", false, SPEC ; "project_cannot_clear_global_policy")]
#[test_case("", "", false, SPEC ; "old_driver")]
fn unavailable_routes_never_receive_a_prompt(
    project_options: &str,
    global: &str,
    saved: bool,
    selector: &str,
) {
    let driver = if project_options.is_empty() {
        DRIVER
            .replace("selectable = true, ", "")
            .replace("model_alias = \"local-cli/fast\",", "")
    } else {
        DRIVER.into()
    };
    let root = fixture(&format!("{driver}\nmaki.setup({{{global}}})"));
    project_config(&root, project_options);
    let mut command = maki(&root);
    if saved {
        fs::write(root.path().join("maki/model"), selector).unwrap();
    } else {
        command.args(["-m", selector]);
    }
    let output = command
        .env("XDG_STATE_HOME", root.path())
        .args(["--trust", "-p", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success() && output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    let reason = if project_options.is_empty() {
        MODEL_UNAVAILABLE
    } else {
        MODEL_BLOCKED
    };
    assert!(error.contains(SPEC) && error.contains(reason), "{error}");
}
