use std::process::Command;

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_branchctl"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn help_describes_offline_scope() {
    let output = cli(&["--help"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("offline"));
    assert!(text.contains("snapshot"));
    assert!(text.contains("branch"));
}

#[test]
fn online_mode_is_explicit_for_branches_and_snapshots() {
    for args in [vec!["branch", "create", "--help"], vec!["snapshot", "--help"]] {
        let output = cli(&args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("--online"));
    }
}

#[test]
fn root_is_required() {
    assert!(!cli(&["list"]).status.success());
}

#[test]
fn missing_lab_does_not_get_created() {
    let path = format!("/tmp/branchctl-missing-{}", std::process::id());
    let output = cli(&["--root", &path, "status"]);
    assert!(!output.status.success());
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn init_refuses_existing_directory_without_modifying_it() {
    let path = std::env::temp_dir().join(format!("branchctl-existing-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("sentinel"), b"keep").unwrap();
    let output = cli(&["--root", path.to_str().unwrap(), "init", "--size-mib", "1024"]);
    assert!(!output.status.success());
    assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), b"keep");
    assert!(!path.join("disk.img").exists());
    std::fs::remove_file(path.join("sentinel")).unwrap();
    std::fs::remove_dir(path).unwrap();
}

#[test]
fn branch_rejects_traversal_before_opening_lab() {
    let output = cli(&["--root", "/tmp/branchctl-absent", "branch", "create", "../escape", "--from", "main"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("name"));
}
