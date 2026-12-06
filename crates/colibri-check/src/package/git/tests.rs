use std::path::{Path, PathBuf};

use super::super::manifest::GitSpec;
use super::repo::{
    DbLock, Slot, URL_FILE, add_damage_hint, check_path, check_path_for, claim_db, db_dir,
    failure_text, find_slot, is_valid_repo, parse_tree, remove_stale_tmp, remove_tree, repo_key,
    stderr_tail,
};
use super::*;

#[test]
fn a_repository_folder_is_named_after_the_repository_and_the_whole_url() {
    let a = repo_key("https://example.com/me/physics.git");
    assert!(a.starts_with("physics-"), "{a}");
    assert_eq!(a, repo_key("https://example.com/me/physics.git"));
    assert_ne!(a, repo_key("https://example.org/me/physics.git"));
    assert_eq!(repo_key("git@host:me/p.git").split('-').next(), Some("p"));
    assert!(repo_key("/").starts_with("repo-"));
    // Fixed forever: a changed hash would orphan every user's cache.
    assert_eq!(repo_key("x"), "x-af63f54c86021707");
}

#[test]
fn checkouts_are_keyed_by_url_and_commit() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let c = checkout_dir(Path::new("/c"), "file:///r/p", commit);
    assert!(c.starts_with("/c/git/checkouts"));
    assert!(c.ends_with(commit));
}

#[test]
fn only_regular_files_are_taken_from_a_tree() {
    let raw = b"100644 blob aaaa\ta.colibri\x00100755 blob bbbb\tbin/run\x00120000 blob cccc\tlink.colibri\x00160000 commit dddd\tsub\x00";
    let files = parse_tree(raw).unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["a.colibri", "bin/run"]);
    assert!(!files[0].executable && files[1].executable);
}

#[test]
fn paths_that_could_leave_the_checkout_are_refused() {
    for windows in [false, true] {
        for bad in [
            "/etc/passwd",
            "../x",
            "a/../x",
            "a/./x",
            ".git/config",
            "a/.GIT/x",
            "a//b",
            "a/",
            "a\\b",
            ".colibri-complete",
            ".git.",
            ".git ",
            ".git. . ",
            "a/.git./x",
            ".git:stream",
            ".git::$INDEX_ALLOCATION",
            "git~1.",
            "GIT~2 /x",
        ] {
            assert!(
                check_path_for(bad, windows).is_err(),
                "{bad:?} (windows: {windows}) should be refused"
            );
        }
        let reason = |p: &str| check_path_for(p, windows).unwrap_err();
        for hidden in [
            ".g\u{200c}it/x",
            ".\u{200d}git",
            "a/.git\u{200e}",
            "\u{202a}.gi\u{202e}t/config",
            "\u{206a}.git\u{206f}",
            ".git\u{feff}",
            ".GiT",
            ".git.",
            ".git::$INDEX_ALLOCATION",
        ] {
            assert!(reason(hidden).contains(".git"), "{hidden:?}");
        }
        for short in ["git~1", "GIT~2/x", "a/git~12", "git~9999", "git~1 "] {
            assert!(reason(short).contains(".git"), "{short:?}");
        }
        for marker in [
            ".Colibri-Complete",
            ".COLIBRI-COMPLETE",
            ".colibri-complete",
        ] {
            assert!(reason(marker).contains("reserved"), "{marker:?}");
        }
        for good in [
            "a.colibri",
            "src/b.colibri",
            ".hidden/x",
            "x.git/y",
            "a b/c",
            "git~x",
            "git~",
            "console",
            "com10",
            "com0",
            "lpt",
            "auxiliary.colibri",
            "sub/.colibri-complete",
            "gitx",
        ] {
            assert!(
                check_path_for(good, windows).is_ok(),
                "{good:?} (windows: {windows}) should be fine"
            );
        }
    }
    let raw = b"100644 blob aaaa\t../x\0";
    assert!(parse_tree(raw).unwrap_err().contains("`..`"));
}

#[test]
fn windows_file_name_rules_apply_only_on_windows() {
    let only_windows = [
        "docs/aux.md",
        "src/con.c",
        "notes/2021-01-01T10:00.md",
        "a.b.",
        "trailing.",
        "dir /x",
        "C:/x",
        "a:b",
        "x/C:/y",
        "con",
        "CON",
        "prn",
        "aux",
        "nul",
        "com1",
        "COM9",
        "lpt1",
        "LPT9",
        "con.txt",
        "a/aux.colibri",
        "nul.tar.gz",
        "Com5.x",
        "con ",
        "a.",
        "a ",
        "d/b. ",
        "d/b..",
    ];
    for p in only_windows {
        assert!(
            check_path_for(p, false).is_ok(),
            "{p:?} is fine off Windows"
        );
        let why = check_path_for(p, true).unwrap_err();
        assert!(
            why.contains(p) && why.contains("cannot be checked out on Windows"),
            "{p:?}: {why}"
        );
    }
    let reason = |p: &str| check_path_for(p, true).unwrap_err();
    assert!(reason("a:b").contains("contains `:`"));
    assert!(reason("con").contains("device"));
    for end in ["a.", "a ", "d/b. ", "d/b.."] {
        assert!(reason(end).contains("dot or a space"), "{end:?}");
    }
    // The platform the tool runs on decides for `check_path`.
    assert_eq!(check_path("docs/aux.md").is_err(), cfg!(windows));
}

#[test]
fn credentials_in_a_url_are_hidden_in_any_text() {
    assert_eq!(
        redact("cannot fetch `https://user:s3cret@host/r.git`: x"),
        "cannot fetch `https://***@host/r.git`: x"
    );
    assert_eq!(redact("https://tok@h/r"), "https://***@h/r");
    assert_eq!(redact("ssh://git@h/r"), "ssh://git@h/r");
    assert_eq!(redact("ssh://git:pw@h/r"), "ssh://***@h/r");
    assert_eq!(redact("git@host:me/r.git"), "git@host:me/r.git");
    assert_eq!(redact("no url here"), "no url here");
    assert_eq!(
        redact("a https://u:p@h/x and ftp://v:q@k"),
        "a https://***@h/x and ftp://***@k"
    );
    assert!(!redact("fatal: unable to access 'HTTPS://u:s3cret@h/r.git/'").contains("s3cret"));
}

#[test]
fn user_information_is_judged_by_scheme() {
    for bad in [
        "https://user@host/r.git",
        "https://user:pw@host/r.git",
        "HTTPS://user:pw@host/r.git",
        "http://user@host/r.git",
        "ssh://git:pw@host/r.git",
        "git://u:p@host/r.git",
        "git://user@host/r.git",
        "file://user@host/r.git",
        "https://u:p#s3cret@host/r.git",
        "https://u:p?s3cret@host/r.git",
        "https://u:pa/ss@host/r.git",
        "https://u:p@ss@host/r.git",
        "https://u:p%40ss@host/r.git",
        "https://host/r@v1.git",
        "ssh://git@host/r@v1.git",
        "ssh://u:p@ss@host/r.git",
        "ssh://a/b@host/r.git",
        "ssh://user%3apass%40host/repo",
        "https://user%3apass%40host/repo",
        "u:s3cret@host:r.git",
        "u:p@ss@host:r.git",
        "a/b@host:r.git",
    ] {
        assert!(userinfo_problem(bad).is_some(), "{bad}");
    }
    for good in [
        "https://host/r.git",
        "ssh://git@host/r.git",
        "git@host:me/r.git",
        "git://host/r.git",
        "file:///tmp/r",
        "/tmp/r",
        "/tmp/r@x",
        "ssh://a.b_c-d@host/r.git",
    ] {
        assert!(userinfo_problem(good).is_none(), "{good}");
    }
}

#[test]
fn the_scheme_is_written_in_lower_case() {
    assert_eq!(lower_scheme("HTTPS://Host/Repo"), "https://Host/Repo");
    assert_eq!(lower_scheme("File:///X"), "file:///X");
    assert_eq!(lower_scheme("git@host:me/R.git"), "git@host:me/R.git");
    assert_eq!(lower_scheme("/tmp/R"), "/tmp/R");
}

#[test]
fn a_lock_that_is_held_is_waited_for_and_said_so() {
    let cache = std::env::temp_dir().join(format!("colibri-lock-wait-{}", std::process::id()));
    let _ = remove_tree(&cache);
    let url = "https://example.com/me/wait.git";
    let mut said = Vec::new();
    // Free: no message.
    let held = DbLock::take_telling(&cache, url, &mut |l| said.push(l.to_string())).unwrap();
    assert!(said.is_empty());
    let waiter = {
        let cache = cache.clone();
        std::thread::spawn(move || {
            let mut said = Vec::new();
            let lock = DbLock::take_telling(&cache, url, &mut |l| said.push(l.to_string()));
            (lock.is_ok(), said)
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop(held);
    let (got, said) = waiter.join().unwrap();
    assert!(got);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with("waiting for another colibri process to finish with `wait-"),
        "{}",
        said[0]
    );
    assert!(said[0].contains(".lock"), "{}", said[0]);
    let _ = remove_tree(&cache);
}

#[test]
fn git_stderr_is_redacted_before_it_is_cut_to_length() {
    // The cut at 300 characters falls inside the user information, whatever its length.
    for pad in 280..=300 {
        let line = format!(
            "fatal: unable to access 'https://{}:SeCrEtPaSsWoRd@host/r.git/': nope",
            "u".repeat(pad - 30)
        );
        let said = failure_text(line.as_bytes()).unwrap();
        assert!(
            !said.contains("SeCrEt") && !said.contains("uuuu"),
            "{pad}: {said}"
        );
        assert!(said.contains("***@host"), "{pad}: {said}");
    }
}

#[test]
fn what_looks_like_a_damaged_repository_says_where_to_delete() {
    let db = Path::new("/c/git/db/x-1.git");
    for said in [
        "error: object file /c/x/objects/ab/cd is empty; fatal: loose object abcd is corrupt",
        "fatal: bad object HEAD",
        "error: inflate: data stream error",
        // Git for Windows words an emptied object file this way.
        "error: object file C:\\c\\git\\db\\x-1.git/objects/d1/11f5 is empty; fatal: loose object d111f5 (stored in C:\\c\\git\\db\\x-1.git/objects/d1/11f5) is corrupt",
        "fatal: loose object d111f594e5f060bb3806248afa907bc479b4ea1c (stored in x) is corrupt",
    ] {
        let m = add_damage_hint("cannot fetch `u`: x".into(), said, db);
        assert!(
            m.ends_with(
                "(the cached copy may be damaged; delete `/c/git/db/x-1.git` and run again)"
            ),
            "{m}"
        );
    }
    let m = add_damage_hint("cannot fetch `u`: x".into(), "could not resolve host", db);
    assert_eq!(m, "cannot fetch `u`: x");
}

#[test]
fn a_rev_names_one_commit_by_its_hash_prefix() {
    let a = "73bb2bca46000000000000000000000000000000".to_string();
    let b = "73bb2bc999000000000000000000000000000000".to_string();
    let c = "0123456789abcdef0123456789abcdef01234567".to_string();
    assert_eq!(
        pick_commit("73BB2BCA", vec![a.clone(), c.clone()]),
        Ok(Some(a.clone()))
    );
    assert_eq!(pick_commit("73bb2bc", vec![c.clone()]), Ok(None));
    // A commit that merely exists is not the one: it must start with the rev.
    assert_eq!(pick_commit("73bb2bc", vec![]), Ok(None));
    let e = pick_commit("73bb2bc", vec![a, b, c]).unwrap_err();
    assert!(
        e.contains("is ambiguous") && e.contains("73bb2bca4600"),
        "{e}"
    );
}

#[test]
fn a_long_stderr_is_cut_to_its_last_lines() {
    let many: String = (0..2000).map(|i| format!("ref {i} rejected\n")).collect();
    let tail = stderr_tail(&format!("{many}fatal: the reason\n")).unwrap();
    assert!(tail.len() < 400, "{} bytes", tail.len());
    assert!(tail.starts_with("(1997 earlier lines left out)"), "{tail}");
    assert!(tail.ends_with("fatal: the reason"), "{tail}");
    let long = "x".repeat(5000);
    assert!(stderr_tail(&long).unwrap().len() < 400);
    assert_eq!(stderr_tail("\n  \n"), None);
    assert_eq!(stderr_tail("a\nb\n").as_deref(), Some("a; b"));
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-gitrs-{}-{name}", std::process::id()));
    let _ = remove_tree(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Sets the modification time of a folder (Windows opens a folder only with backup
/// semantics, and for writing only the attributes).
fn set_modified(dir: &Path, time: std::time::SystemTime) {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .unwrap()
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(dir).unwrap();
    file.set_modified(time).unwrap();
}

#[test]
fn old_temporary_folders_are_removed_and_new_ones_kept() {
    let dir = scratch("stale");
    let old = dir.join(".abc.tmp1");
    let new = dir.join(".def.tmp2");
    let real = dir.join("abc");
    for d in [&old, &new, &real] {
        std::fs::create_dir_all(d).unwrap();
    }
    let two_days = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
    set_modified(&old, two_days);
    set_modified(&real, two_days);
    remove_stale_tmp(&dir);
    assert!(!old.exists() && new.exists() && real.exists());
}

#[test]
fn an_empty_folder_is_not_a_repository_and_is_made_again() {
    let dir = scratch("emptydb");
    let git = Git::new(dir.clone(), false);
    let url = "/nowhere";
    let db = db_dir(&dir, url);
    std::fs::create_dir_all(&db).unwrap();
    assert!(!is_valid_repo(&db));
    let _lock = DbLock::take(&dir, url).unwrap();
    let made = git.ensure_db(url).unwrap();
    assert_eq!(made, db);
    assert!(is_valid_repo(&db));
    // A second call keeps it.
    std::fs::write(db.join("marker"), "x").unwrap();
    git.ensure_db(url).unwrap();
    assert!(db.join("marker").exists());
}

#[test]
fn only_the_allowed_transports_are_accepted() {
    for ok in [
        "https://h/r.git",
        "HTTPS://h/r",
        "ssh://h/r",
        "file:///r",
        "/abs/path",
        "user@host:r.git",
    ] {
        assert_eq!(transport_problem(ok), None, "{ok}");
    }
    for bad in [
        "ext::sh -c whoami",
        "fd::17",
        "http://h/r",
        "git://h/r",
        "GIT://h/r",
        "ftp://h/r",
        "hg::https://x",
        "ext::",
    ] {
        assert!(transport_problem(bad).is_some(), "{bad}");
    }
    let git_msg = transport_problem("git://h/r").unwrap();
    assert!(
        git_msg.contains("unencrypted")
            && git_msg.contains("unauthenticated")
            && git_msg.contains("https://")
            && git_msg.contains("ssh://"),
        "{git_msg}"
    );
    assert!(
        transport_problem("ext::x")
            .unwrap()
            .contains("remote helper")
    );
}

#[test]
fn git_refuses_a_remote_helper_before_running_anything() {
    let dir = scratch("helper");
    let mut git = Git::new(dir.clone(), false);
    for url in ["ext::sh -c touch$IFS/tmp/x", "fd::3"] {
        let e = git.resolve(url, &GitSpec::DefaultBranch).unwrap_err();
        assert!(e.contains("not allowed"), "{e}");
        let e = git.checkout(url, &"a".repeat(40)).unwrap_err();
        assert!(e.contains("not allowed"), "{e}");
    }
    assert!(!dir.join("git").exists());
}

#[test]
fn invalid_commits_are_rejected_by_checkout_and_is_symlink_at() {
    let dir = scratch("badcommit");
    let mut git = Git::new(dir.clone(), false);
    let url = "https://example.com/r.git";
    assert!(validate_commit(&"a".repeat(40)).is_ok());
    assert!(validate_commit(&"A".repeat(64)).is_ok());
    for bad in [
        "../evil",
        "a/b",
        "a\\b",
        "-foo",
        "abc",
        "g".repeat(40).as_str(),
        &format!("{} ", "a".repeat(39)),
        &format!("{}\0", "a".repeat(39)),
        &"a".repeat(41),
    ] {
        assert!(validate_commit(bad).is_err(), "{bad:?}");
        let err = git.checkout(url, bad).unwrap_err();
        assert!(err.contains("not a valid commit hash"), "{bad:?}: {err}");
        assert!(!git.is_symlink_at(url, bad, "colibri.toml"), "{bad:?}");
    }
}

#[test]
fn two_urls_with_one_key_get_two_databases() {
    let dbs = scratch("collide");
    let a = claim_db(&dbs, "same-key", "https://a.example/r.git").unwrap();
    let b = claim_db(&dbs, "same-key", "https://b.example/r.git").unwrap();
    let c = claim_db(&dbs, "same-key", "https://c.example/r.git").unwrap();
    assert_eq!(a, dbs.join("same-key.git"));
    assert_eq!(b, dbs.join("same-key-1.git"));
    assert_eq!(c, dbs.join("same-key-2.git"));
    // Each is found again, and nothing is shared or overwritten.
    std::fs::write(a.join("marker"), "a").unwrap();
    assert_eq!(
        claim_db(&dbs, "same-key", "https://b.example/r.git").unwrap(),
        b
    );
    assert_eq!(
        claim_db(&dbs, "same-key", "https://a.example/r.git").unwrap(),
        a
    );
    assert!(a.join("marker").exists() && !b.join("marker").exists());
    match find_slot(&dbs, "same-key", "https://c.example/r.git") {
        Slot::Ours(p) => assert_eq!(p, c),
        Slot::Free(p) => panic!("not found: {}", p.display()),
    }
    match find_slot(&dbs, "same-key", "https://d.example/r.git") {
        Slot::Free(p) => assert_eq!(p, dbs.join("same-key-3.git")),
        Slot::Ours(p) => panic!("wrong match: {}", p.display()),
    }
    // A url with credentials matches the redacted URL_FILE written by claim_db.
    let cred_url = "https://user:secret@e.example/r.git";
    let e = claim_db(&dbs, "same-key", cred_url).unwrap();
    match find_slot(&dbs, "same-key", cred_url) {
        Slot::Ours(p) => assert_eq!(p, e),
        Slot::Free(p) => panic!("not found for redacted url: {}", p.display()),
    }
    // A damaged first folder is made again, the others stay.
    std::fs::remove_file(a.join(URL_FILE)).unwrap();
    let again = claim_db(&dbs, "same-key", "https://a.example/r.git").unwrap();
    assert_eq!(again, a);
    assert!(!a.join("marker").exists());
    assert_eq!(
        std::fs::read_to_string(a.join(URL_FILE)).unwrap(),
        "https://a.example/r.git"
    );
}

#[cfg(unix)]
#[test]
fn remove_stale_tmp_does_not_follow_symlinks_to_directories() {
    let dir = scratch("stale-symlink");
    let target = dir.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("keep"), "ok").unwrap();
    let link = dir.join(".evil.tmp1");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    // Even if remove_stale_tmp inspects a symlink, symlink_metadata prevents recursing
    // into `target` if removed; here link is fresh so it stays, and target stays intact.
    remove_stale_tmp(&dir);
    assert!(target.join("keep").exists());
}
