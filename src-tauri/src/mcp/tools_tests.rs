use super::*;
use std::fs;

fn checkout() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    git::git(&root, &["init", "-qb", "main"]).unwrap();
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::write(root.join("src/nested/file.wal"), "reviewed change\n").unwrap();
    (dir, git::open_repo(&root).unwrap().root)
}

#[test]
fn get_patch_accepts_mixed_separators() {
    let (_dir, root) = checkout();
    let repositories = BTreeMap::from([("example".to_string(), root)]);
    let result = call(
        &repositories,
        "get_patch",
        json!({
            "pair": ["refs/heads/main", WORKTREE],
            "path": r"src\nested/file.wal"
        }),
    )
    .unwrap();
    assert_eq!(result["file"]["path"], "src/nested/file.wal");
}

#[cfg(unix)]
#[test]
fn get_patch_prefers_exact_git_paths_with_literal_backslashes() {
    let (_dir, root) = checkout();
    let path = r"src\nested/file.wal";
    fs::create_dir(root.join(r"src\nested")).unwrap();
    fs::write(root.join(path), "distinct file\n").unwrap();
    let repositories = BTreeMap::from([("example".to_string(), root)]);
    let result = call(
        &repositories,
        "get_patch",
        json!({"pair": ["refs/heads/main", WORKTREE], "path": path}),
    )
    .unwrap();
    assert_eq!(result["file"]["path"], path);
}

#[cfg(windows)]
#[test]
fn list_repositories_normalizes_wsl_unc_paths() {
    let path = PathBuf::from(r"//wsl.localhost/Ubuntu\home\dev/project");
    let normalized = r"\\wsl.localhost\Ubuntu\home\dev\project";
    let repositories = BTreeMap::from([("configured name".to_owned(), path)]);
    let listed = call(&repositories, "list_repositories", json!({})).unwrap();
    assert_eq!(
        listed["repositories"],
        json!([{"repoId": "configured name", "path": normalized}])
    );
}

#[test]
fn agent_suggestions_require_the_reviewed_patch_and_apply_only_on_its_branch() {
    let (dir, root) = checkout();
    let run = |args: &[&str]| git::git(&root, args).unwrap();
    let commit = |message: &str| {
        run(&["add", "--all"]);
        run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            message,
        ]);
    };
    commit("Base");
    run(&["switch", "-qc", "feature"]);
    let file = root.join("src/nested/file.wal");
    fs::write(&file, "feature change\n").unwrap();
    commit("Feature");
    let repo = git::open_repo(&root).unwrap();
    let pair = ["refs/heads/main", "refs/heads/feature"];
    let repositories = BTreeMap::from([("example".to_string(), root.clone())]);
    let patch = call(
        &repositories,
        "get_patch",
        json!({"pair": pair, "path": r"src\nested/file.wal"}),
    )
    .unwrap();
    let mut args = json!({
        "tool": "create_comment",
        "pair": pair,
        "path": r"src\nested/file.wal",
        "patchId": patch["patchId"],
        "side": "new",
        "startLine": 1,
        "author": "Reviewer",
        "body": "Use the validated value.",
        "suggestion": "accepted value"
    });
    let mut store = Store::at(&dir.path().join("reviews")).unwrap();
    let mut save = |args| match serde_json::from_value(args).unwrap() {
        Call::CreateComment(request) => create_comment(&repo, &mut store, request),
        _ => unreachable!(),
    };
    let mut stale = args.clone();
    stale["patchId"] = json!("stale");
    assert_eq!(
        save(stale).unwrap_err(),
        "The reviewed patch changed. Call get_patch and review it again."
    );
    let note = save(args.take()).unwrap()["comment"].clone();
    assert_eq!(note["author"], "Reviewer");
    assert_eq!(note["new"], json!([1, 1]));
    assert_eq!(note["target_branch"], pair[1]);
    assert_eq!(note["path"], "src/nested/file.wal");
    let id = note["id"].as_i64().unwrap();
    assert_eq!(store.notes(&repo).unwrap(), vec![note.clone()]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "feature change\n");

    run(&["switch", "-qc", "same-tip"]);
    let other = git::open_repo(&root).unwrap();
    let other_comparison = git::compare(&other, pair[0], &other.checkout).unwrap();
    let err = crate::suggestions::apply(
        &mut store,
        &other,
        &other_comparison,
        &other_comparison.files[0],
        &note,
        &note,
    )
    .unwrap_err();
    assert_eq!(
        err,
        "Check out the suggestion's target branch before applying."
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "feature change\n");

    run(&["switch", "-q", "feature"]);
    let repo = git::open_repo(&root).unwrap();
    let c = git::compare(&repo, pair[0], pair[1]).unwrap();
    store.set_resolved(&repo, id, true).unwrap();
    assert!(crate::suggestions::apply(&mut store, &repo, &c, &c.files[0], &note, &note).is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(), "feature change\n");
    store.set_resolved(&repo, id, false).unwrap();
    crate::suggestions::apply(&mut store, &repo, &c, &c.files[0], &note, &note).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "accepted value\n");
    assert_eq!(
        comment(&repo, &store, id).unwrap()["applied_location"]["branch"],
        pair[1]
    );
    assert!(run(&["diff", "--cached", "--name-only"]).is_empty());
}
