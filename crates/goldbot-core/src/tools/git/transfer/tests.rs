use std::{fs, path::Path};

use super::super::{run, status, text, worktrees};

fn commit(root: &Path, message: &str) {
    run(
        root,
        &[
            "-c",
            "user.name=Goldesk Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
        ],
    )
    .unwrap();
}

fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run(root, &["init", "-b", "main"]).unwrap();
    run(root, &["config", "core.autocrlf", "false"]).unwrap();
    fs::write(root.join(".gitignore"), "*.ignored\n").unwrap();
    for name in ["note.txt", "other.txt", "remove.txt"] {
        fs::write(root.join(name), "base\n").unwrap();
    }
    run(root, &["add", "."]).unwrap();
    commit(root, "base");
    dir
}

#[test]
fn repeated_handoffs_copy_only_new_edits_and_leave_the_main_index_alone() {
    let dir = repository();
    let root = dir.path().canonicalize().unwrap();
    let note = root.join("note.txt");
    fs::write(&note, "staged\n").unwrap();
    run(&root, &["add", "note.txt"]).unwrap();
    fs::write(&note, "local\n").unwrap();
    fs::write(root.join("原始 文件.bin"), [0, 255, 1]).unwrap();
    fs::write(root.join("local.ignored"), "private").unwrap();
    let index = || run(&root, &["ls-files", "--stage", "-z"]).unwrap();
    let original_index = index();
    let tree = worktrees(&root)
        .unwrap()
        .create_managed(None, None)
        .unwrap();
    let prepare = || worktrees(&tree).unwrap().prepare_handoff();

    // 初次检出携带的内容是比较基准，不能再作为工作树的新修改带回。
    assert_eq!(fs::read(tree.join("note.txt")).unwrap(), b"local\n");
    assert_eq!(text(&tree, &["show", ":note.txt"]).unwrap(), "staged\n");
    assert_eq!(fs::read(tree.join("原始 文件.bin")).unwrap(), [0, 255, 1]);
    assert!(!tree.join("local.ignored").exists());
    assert!(prepare().is_err());
    assert_eq!(index(), original_index);

    fs::write(root.join("other.txt"), "main only\n").unwrap();
    fs::write(tree.join("note.txt"), "intermediate\n").unwrap();
    run(&tree, &["add", "note.txt"]).unwrap();
    fs::write(tree.join("note.txt"), "first\n").unwrap();
    fs::remove_file(tree.join("remove.txt")).unwrap();
    fs::write(tree.join("new.bin"), [0, 128, 255, 0]).unwrap();
    fs::write(tree.join("tree.ignored"), "temporary").unwrap();
    let first = prepare().unwrap();
    assert_eq!(first.destination(), root);
    let mut paths = first.paths().to_vec();
    paths.sort();
    assert_eq!(paths, ["new.bin", "note.txt", "remove.txt"]);
    assert_eq!(fs::read(&note).unwrap(), b"local\n");
    first.apply().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"first\n");
    assert_eq!(fs::read(root.join("new.bin")).unwrap(), [0, 128, 255, 0]);
    assert!(!root.join("remove.txt").exists());
    assert!(!root.join("tree.ignored").exists());
    assert_eq!(fs::read(root.join("other.txt")).unwrap(), b"main only\n");
    assert_eq!(fs::read(root.join("local.ignored")).unwrap(), b"private");
    assert_eq!(index(), original_index);
    assert!(prepare().is_err());

    // 同一文件可再次带回，工作树中已暂存和未暂存的两个版本仍各自保留。
    fs::write(tree.join("note.txt"), "second\n").unwrap();
    let second = prepare().unwrap();
    assert_eq!(second.paths(), ["note.txt"]);
    second.apply().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    assert_eq!(index(), original_index);
    assert_eq!(
        text(&tree, &["show", ":note.txt"]).unwrap(),
        "intermediate\n"
    );
    assert_eq!(fs::read(tree.join("note.txt")).unwrap(), b"second\n");
}

#[test]
fn conflicts_and_changes_after_confirmation_reject_the_whole_handoff() {
    let dir = repository();
    let root = dir.path();
    let tree = worktrees(root).unwrap().create_managed(None, None).unwrap();
    let prepare = || worktrees(&tree).unwrap().prepare_handoff();
    let source = tree.join("other.txt");
    let destination = root.join("other.txt");
    fs::write(tree.join("note.txt"), "first file\n").unwrap();
    fs::write(&source, "tree\n").unwrap();
    fs::write(&destination, "local\n").unwrap();
    assert!(prepare().is_err());
    assert_eq!(fs::read(&destination).unwrap(), b"local\n");

    fs::write(&destination, "base\n").unwrap();
    let stale_source = prepare().unwrap();
    fs::write(&source, "new tree\n").unwrap();
    assert!(stale_source.apply().is_err());
    assert_eq!(fs::read(&destination).unwrap(), b"base\n");
    assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"base\n");

    let stale_destination = prepare().unwrap();
    fs::write(&destination, "new local\n").unwrap();
    assert!(stale_destination.apply().is_err());
    assert_eq!(fs::read(&destination).unwrap(), b"new local\n");
    assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"base\n");
    assert_eq!(fs::read(&source).unwrap(), b"new tree\n");
}

#[test]
fn handoff_never_overwrites_an_assume_unchanged_file_or_copies_newly_ignored_contents() {
    let dir = repository();
    let root = dir.path();
    fs::write(root.join("private.txt"), "original").unwrap();
    let tree = worktrees(root).unwrap().create_managed(None, None).unwrap();
    run(root, &["update-index", "--assume-unchanged", "note.txt"]).unwrap();
    fs::write(root.join("note.txt"), "hidden local edit").unwrap();
    fs::write(tree.join("note.txt"), "from tree").unwrap();
    assert!(worktrees(&tree).unwrap().prepare_handoff().is_err());
    assert_eq!(
        fs::read(root.join("note.txt")).unwrap(),
        b"hidden local edit"
    );
    fs::write(tree.join("note.txt"), "base\n").unwrap();
    fs::write(tree.join(".gitignore"), "private.txt\n").unwrap();
    fs::write(tree.join("private.txt"), "sensitive").unwrap();
    assert!(worktrees(&tree).unwrap().prepare_handoff().is_err());
    assert_eq!(fs::read(root.join("private.txt")).unwrap(), b"original");
}

#[test]
fn committed_worktree_edits_exclude_differences_between_starting_branches() {
    let dir = repository();
    let root = dir.path();
    run(root, &["branch", "older"]).unwrap();
    fs::write(root.join("other.txt"), "main version\n").unwrap();
    fs::write(root.join("main-only.txt"), "keep\n").unwrap();
    run(root, &["add", "."]).unwrap();
    commit(root, "main advanced");

    let tree = worktrees(root)
        .unwrap()
        .create_managed(None, Some("older"))
        .unwrap();
    let checkout = worktrees(&tree).unwrap();
    assert!(checkout.is_detached());
    assert_eq!(fs::read(tree.join("other.txt")).unwrap(), b"base\n");
    assert!(!tree.join("main-only.txt").exists());
    assert!(checkout.prepare_handoff().is_err());
    checkout.create_branch("feature/edits").unwrap();
    fs::write(tree.join("note.txt"), "committed edit\n").unwrap();
    run(&tree, &["add", "note.txt"]).unwrap();
    commit(&tree, "committed change");
    assert!(status(&tree).unwrap().changes.is_empty());

    let handoff = worktrees(&tree).unwrap().prepare_handoff().unwrap();
    assert_eq!(handoff.paths(), ["note.txt"]);
    handoff.apply().unwrap();
    assert_eq!(
        fs::read(root.join("note.txt")).unwrap(),
        b"committed edit\n"
    );
    assert_eq!(fs::read(root.join("other.txt")).unwrap(), b"main version\n");
    assert_eq!(fs::read(root.join("main-only.txt")).unwrap(), b"keep\n");
    let main = status(root).unwrap();
    assert_eq!(main.branch, "main");
    assert_eq!(main.changes.len(), 1);
    assert!(!main.changes[0].staged);
}

#[test]
fn subproject_carries_staged_deletions_and_nested_files_only_within_its_scope() {
    let dir = repository();
    let root = dir.path().canonicalize().unwrap();
    let project = root.join("项目");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("src/old"), "old").unwrap();
    fs::write(project.join("src/edit"), "base").unwrap();
    run(&root, &["add", "."]).unwrap();
    commit(&root, "project");
    fs::remove_file(project.join("src/old")).unwrap();
    fs::write(project.join("src/edit"), "stage").unwrap();
    fs::write(root.join("note.txt"), "outside").unwrap();
    run(&root, &["add", "."]).unwrap();
    fs::write(project.join("src/edit"), "unstaged").unwrap();
    fs::write(project.join("src/untracked"), "extra").unwrap();
    let tree = worktrees(&project)
        .unwrap()
        .create_managed(None, None)
        .unwrap();
    assert!(!tree.join("src/old").exists());
    assert_eq!(text(&tree, &["show", ":项目/src/edit"]).unwrap(), "stage");
    assert_eq!(fs::read(tree.join("src/edit")).unwrap(), b"unstaged");
    assert_eq!(fs::read(tree.join("src/untracked")).unwrap(), b"extra");
    assert_eq!(
        fs::read(tree.parent().unwrap().join("note.txt")).unwrap(),
        b"base\n"
    );
    assert_eq!(text(&tree, &["show", ":note.txt"]).unwrap(), "base\n");
    fs::write(tree.parent().unwrap().join("note.txt"), "outside worktree").unwrap();
    fs::write(tree.join("src/edit"), "new").unwrap();
    let plan = worktrees(&tree).unwrap().prepare_handoff().unwrap();
    assert_eq!(plan.paths(), ["src/edit"]);
    assert_eq!(plan.destination(), project);
    plan.apply().unwrap();
    assert_eq!(fs::read(project.join("src/edit")).unwrap(), b"new");
    assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"outside");
}

#[test]
fn failed_handoff_restores_prior_files_if_final_record_cannot_be_saved() {
    use super::{Edit, apply_edits, version};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let from = root.join("from");
    let to = root.join("to");
    fs::create_dir(&from).unwrap();
    fs::create_dir(&to).unwrap();
    fs::write(to.join("edit"), b"original").unwrap();
    fs::write(to.join("remove"), b"original").unwrap();
    fs::write(from.join("edit"), b"new").unwrap();
    fs::write(from.join("add"), b"new").unwrap();
    let edits = ["edit", "remove", "add"]
        .into_iter()
        .map(|name| {
            Edit::prepare(
                &from,
                &to,
                name,
                &version(&to.join(name)).unwrap(),
                &version(&from.join(name)).unwrap(),
            )
            .unwrap()
        })
        .collect();
    assert!(apply_edits(edits, || anyhow::bail!("模拟磁盘写入失败")).is_err());
    assert_eq!(fs::read(to.join("edit")).unwrap(), b"original");
    assert_eq!(fs::read(to.join("remove")).unwrap(), b"original");
    assert!(!to.join("add").exists());
    assert_eq!(fs::read_dir(&to).unwrap().count(), 2);
}

#[test]
fn worktree_metadata_writes_neutral_name_reads_legacy_fallback_and_cleans_both() {
    use super::{LEGACY_RECORD_FILE, RECORD_FILE, cleanup_records, find_record_path, record_path};

    let dir = repository();
    let root = dir.path().canonicalize().unwrap();
    let tree = worktrees(&root)
        .unwrap()
        .create_managed(None, None)
        .unwrap();

    // 1. 新建工作树统一写入中立文件名 goldbot-worktree.json。
    let neutral = record_path(&tree).unwrap();
    assert_eq!(
        neutral.file_name().and_then(|n| n.to_str()),
        Some(RECORD_FILE)
    );
    let legacy = neutral.with_file_name(LEGACY_RECORD_FILE);
    assert!(neutral.is_file());
    assert!(!legacy.exists());
    assert_eq!(
        find_record_path(&tree).unwrap().as_deref(),
        Some(neutral.as_path())
    );

    // 2. 存量工作树仅有旧名 goldesk-worktree.json 时，读取回退兼容且回写迁移到中立名。
    fs::rename(&neutral, &legacy).unwrap();
    assert!(!neutral.exists() && legacy.is_file());
    assert_eq!(
        find_record_path(&tree).unwrap().as_deref(),
        Some(legacy.as_path())
    );
    let checkout = worktrees(&tree).unwrap();
    assert!(checkout.can_handoff());
    fs::write(tree.join("note.txt"), "from legacy\n").unwrap();
    let handoff = checkout.prepare_handoff().unwrap();
    assert_eq!(handoff.paths(), ["note.txt"]);
    handoff.apply().unwrap();
    assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"from legacy\n");
    assert!(neutral.is_file());
    assert!(!legacy.exists());

    // 3. 新旧文件并存时优先读取中立名，清理时两者一并移除。
    fs::write(&legacy, "corrupted legacy should be ignored").unwrap();
    assert_eq!(
        find_record_path(&tree).unwrap().as_deref(),
        Some(neutral.as_path())
    );
    fs::write(tree.join("note.txt"), "prefer neutral\n").unwrap();
    let next = worktrees(&tree).unwrap().prepare_handoff().unwrap();
    assert_eq!(next.paths(), ["note.txt"]);

    cleanup_records(&tree).unwrap();
    assert!(!neutral.exists() && !legacy.exists());
    assert_eq!(find_record_path(&tree).unwrap(), None);
    assert!(!worktrees(&tree).unwrap().can_handoff());

    // 仅存在旧文件或都不存在时清理也正常成功。
    fs::write(&legacy, "{}").unwrap();
    cleanup_records(&tree).unwrap();
    assert!(!legacy.exists());
    cleanup_records(&tree).unwrap();
}
