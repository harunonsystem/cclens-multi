use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(label: &str) -> PathBuf {
    let n = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
    let root = env::temp_dir().join(format!(
        "cclens-privacy-hook-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn run(dir: &Path, program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn prepare_checkout(root: &Path) -> String {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::create_dir_all(root.join(".lefthook/pre-push")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::copy(
        manifest.join(".lefthook/pre-push/privacy.sh"),
        root.join(".lefthook/pre-push/privacy.sh"),
    )
    .unwrap();
    fs::copy(
        manifest.join("scripts/check-identity.sh"),
        root.join("scripts/check-identity.sh"),
    )
    .unwrap();
    fs::copy(
        manifest.join(".betterleaks.toml"),
        root.join(".betterleaks.toml"),
    )
    .unwrap();

    let empty_hooks = root.join("empty-hooks");
    fs::create_dir_all(&empty_hooks).unwrap();
    let hooks = empty_hooks.to_string_lossy().into_owned();
    assert!(run(root, "git", &["init", "-q"]).status.success());
    assert!(
        run(root, "git", &["config", "user.name", "Fixture"])
            .status
            .success()
    );
    assert!(
        run(
            root,
            "git",
            &[
                "config",
                "user.email",
                "34958457+harunonsystem@users.noreply.github.com",
            ],
        )
        .status
        .success()
    );
    fs::write(root.join("fixture.txt"), "synthetic\n").unwrap();
    assert!(run(root, "git", &["add", "fixture.txt"]).status.success());
    assert!(
        run(
            root,
            "git",
            &[
                "-c",
                &format!("core.hooksPath={hooks}"),
                "commit",
                "-q",
                "-m",
                "test: synthetic fixture",
            ],
        )
        .status
        .success()
    );
    let head = run(root, "git", &["rev-parse", "HEAD"]);
    assert!(head.status.success());
    String::from_utf8(head.stdout).unwrap().trim().to_string()
}

fn shell_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    assert!(!value.contains('\''));
    value.into_owned()
}

fn shell_interpreter() -> String {
    for directory in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join("bash");
        if let Ok(metadata) = fs::metadata(&candidate)
            && metadata.permissions().mode() & 0o111 != 0
        {
            let path = candidate.to_string_lossy().into_owned();
            assert!(!path.contains(char::is_whitespace), "{path}");
            return path;
        }
    }
    panic!("bash is required for the privacy hook fixture")
}

fn write_fake_mise(path: &Path, scanner: Option<&Path>) {
    let shell = shell_interpreter();
    let body = if let Some(scanner) = scanner {
        format!(
            "#!{shell}\nif [ \"$1\" = '-C' ] && [ \"$3\" = 'which' ] && [ \"$4\" = 'betterleaks' ]; then\n  printf '%s\\n' '{}'\n  exit 0\nfi\nprintf 'unexpected mise invocation\\n' >&2\nexit 42\n",
            shell_path(scanner)
        )
    } else {
        format!(
            "#!{shell}\nprintf 'called\\n' >> mise-called\nprintf 'betterleaks is not installed for this project\\n' >&2\nexit 42\n"
        )
    };
    write_executable(path, &body);
}

fn write_scanner(path: &Path, log: &Path, exit_code: i32) {
    let shell = shell_interpreter();
    write_executable(
        path,
        &format!(
            "#!{shell}\nprintf '%s\\n' \"$*\" > '{}'\nexit {exit_code}\n",
            shell_path(log)
        ),
    );
}

fn run_hook_input(root: &Path, path_value: &str, input: &str) -> Output {
    let mut child = Command::new("bash")
        .arg(root.join(".lefthook/pre-push/privacy.sh"))
        .current_dir(root)
        .env("PATH", path_value)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn run_hook(root: &Path, path_value: &str, head: &str) -> Output {
    run_hook_input(
        root,
        path_value,
        &format!(
            "refs/heads/fixture {head} refs/heads/fixture 0000000000000000000000000000000000000000\n"
        ),
    )
}

fn fixture_with_path_resolution() -> (PathBuf, String, PathBuf, PathBuf, PathBuf) {
    let root = scratch_dir("mise-resolution");
    let head = prepare_checkout(&root);
    let fakebin = root.join("fakebin");
    let correctbin = root.join("correctbin");
    fs::create_dir_all(&fakebin).unwrap();
    fs::create_dir_all(&correctbin).unwrap();
    let wrong_log = root.join("path-scan.log");
    (root, head, fakebin, correctbin, wrong_log)
}

fn fixture_path(fakebin: &Path) -> String {
    format!(
        "{}:{}",
        fakebin.display(),
        env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn pre_push_uses_the_scanner_declared_by_mise_instead_of_path() {
    let (root, head, fakebin, correctbin, wrong_log) = fixture_with_path_resolution();
    let correct_log = root.join("correct-scan.log");
    let correct_scanner = correctbin.join("betterleaks");
    write_scanner(&correct_scanner, &correct_log, 0);
    write_scanner(&fakebin.join("betterleaks"), &wrong_log, 99);
    write_fake_mise(&fakebin.join("mise"), Some(&correct_scanner));

    let output = run_hook(&root, &fixture_path(&fakebin), &head);

    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        correct_log.exists(),
        "the mise-declared scanner did not run; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !wrong_log.exists(),
        "the wrong PATH scanner ran before the mise-declared scanner"
    );
    let invocation = fs::read_to_string(correct_log).unwrap();
    assert!(invocation.contains("--log-opts="), "{invocation}");
    assert!(
        invocation.contains("--include=commit-messages"),
        "{invocation}"
    );
}

#[test]
fn pre_push_fails_closed_when_mise_cannot_resolve_the_declared_scanner() {
    let (root, head, fakebin, correctbin, wrong_log) = fixture_with_path_resolution();
    write_scanner(
        &correctbin.join("betterleaks"),
        &root.join("correct-scan.log"),
        0,
    );
    write_scanner(&fakebin.join("betterleaks"), &wrong_log, 0);
    write_fake_mise(&fakebin.join("mise"), None);

    let output = run_hook(&root, &fixture_path(&fakebin), &head);

    assert!(
        !output.status.success(),
        "the hook unexpectedly succeeded: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !wrong_log.exists(),
        "an undeclared PATH scanner ran after mise resolution failed"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("betterleaks"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pre_push_branch_deletion_does_not_resolve_the_scanner() {
    let (root, head, fakebin, correctbin, wrong_log) = fixture_with_path_resolution();
    write_scanner(
        &correctbin.join("betterleaks"),
        &root.join("correct-scan.log"),
        0,
    );
    write_scanner(&fakebin.join("betterleaks"), &wrong_log, 0);
    write_fake_mise(&fakebin.join("mise"), None);
    let zero = "0000000000000000000000000000000000000000";
    let input = format!("refs/heads/deleted {zero} refs/heads/deleted {head}\n");

    let output = run_hook_input(&root, &fixture_path(&fakebin), &input);

    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !root.join("mise-called").exists(),
        "scanner resolution ran for a deletion-only push"
    );
    assert!(!wrong_log.exists());
}

#[test]
fn pre_push_propagates_a_scanner_failure() {
    let (root, head, fakebin, correctbin, wrong_log) = fixture_with_path_resolution();
    let correct_log = root.join("correct-scan.log");
    let correct_scanner = correctbin.join("betterleaks");
    write_scanner(&correct_scanner, &correct_log, 7);
    write_scanner(&fakebin.join("betterleaks"), &wrong_log, 0);
    write_fake_mise(&fakebin.join("mise"), Some(&correct_scanner));

    let output = run_hook(&root, &fixture_path(&fakebin), &head);

    assert_eq!(output.status.code(), Some(7));
    assert!(correct_log.exists());
    assert!(!wrong_log.exists());
}
