//! Redirections of a virtual working copy from the command line: `urd redirect add`, `list`
//! and `remove`, each path given from the working directory; a build's output under a
//! redirected path is on the local disk, and nothing of it is in the status, the diff or a
//! commit; the paths the working copy holds anything at are refused, as are `.urd` and a path
//! inside or above a redirection; `urd node status` counts the folders, and `urd unmount`
//! takes them. A working copy its daemon could not mount is redirected in its record, and
//! shows the link once mounted.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests look at a mount through the kernel, as a program does"
)]

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use urd_cli::Exit;

use crate::common::{ok, person, urd};
use crate::mounts::{
    blocking, doc, failed, is_mounted, kept_at, mounting, on_mounts, up, workspace_of,
};
use crate::node::{published, with};

/// The details of the failure `redirect-refused` that `ran` gave.
fn refused(ran: &crate::support::Ran) -> Value {
    failed(ran, "redirect-refused", Exit::Error)["details"].clone()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one working copy's redirections, from the first to the unmount"
)]
fn a_redirected_path_keeps_a_build_s_output_on_the_local_disk_out_of_status_diff_and_commit() {
    on_mounts("redirect", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 14).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        ok(&env, &root, &vars, &["clone", &server.url(), "v"]).await;
        let v = root.join("v");
        let id = workspace_of(&v).await;
        let folders = node.join("redirections").join(&id);
        let target = folders.join("target");
        let out = folders.join("dir1").join("out");

        // Added from the top, and from a folder below, each path from where it is given.
        let added = doc(&ok(&env, &v, &vars, &["redirect", "add", "target", "--json"]).await);
        assert_eq!(
            added,
            json!({
                "schema": "urd.redirect.v1",
                "action": "added",
                "path": "target",
                "folder": target.display().to_string(),
                "discarded": false,
            })
        );
        let text = ok(&env, &v.join("dir1"), &vars, &["redirect", "add", "out"]).await;
        assert_eq!(
            text,
            format!("redirected out: a link to {}\n", out.display())
        );
        let at = v.clone();
        let pointed = blocking(move || fs::read_link(at.join("target")).unwrap()).await;
        assert_eq!(pointed, target);

        // Listed, in the order of paths, each with its folder; for a person from where asked.
        let listed = doc(&ok(&env, &v, &vars, &["redirect", "list", "--json"]).await);
        assert_eq!(
            listed,
            json!({
                "schema": "urd.redirections.v1",
                "top": v.display().to_string(),
                "redirections": [
                    {"path": "dir1/out", "folder": out.display().to_string()},
                    {"path": "target", "folder": target.display().to_string()},
                ],
            })
        );
        let text = ok(&env, &v.join("dir1"), &vars, &["redirect", "list"]).await;
        let up = Path::new("..").join("target");
        assert_eq!(
            text,
            format!(
                "out -> {}\n{} -> {}\n",
                out.display(),
                up.display(),
                target.display()
            )
        );

        // A build writes under it: on the local disk, and nothing of it is a change.
        let at = v.clone();
        blocking(move || {
            let deps = at.join("target").join("debug").join("deps");
            fs::create_dir_all(&deps).unwrap();
            fs::write(deps.join("libv.rlib"), vec![7_u8; 4 << 20]).unwrap();
            fs::write(at.join("dir1").join("out").join("log"), b"built\n").unwrap();
        })
        .await;
        assert_eq!(
            fs::metadata(target.join("debug/deps/libv.rlib"))
                .unwrap()
                .len(),
            4 << 20
        );
        let status = doc(&ok(&env, &v, &vars, &["status", "--json"]).await);
        assert_eq!(status["changes"], json!([]), "{status}");
        let diff = doc(&ok(&env, &v, &vars, &["diff", "--json"]).await);
        assert_eq!(diff["changes"], json!([]), "{diff}");
        let ran = urd(&env, &v, &vars, &["commit", "-m", "nothing", "--json"]).await;
        failed(&ran, "nothing-to-commit", Exit::Error);
        let counted = doc(&ok(&env, &root, &vars, &["node", "status", "--json"]).await);
        assert!(
            counted["redirected"].as_u64().unwrap() >= 4 << 20,
            "{counted}"
        );
        let text = ok(&env, &root, &vars, &["node", "status"]).await;
        assert!(text.contains("its redirected folders take 4."), "{text}");

        // Refused: a path the working copy holds, tracked or not; `.urd`; a path inside or
        // above another; one outside the working copy, and the top.
        let cases: [(&[&str], Value); 5] = [
            (
                &["dir2"],
                json!({"path": "dir2", "reason": "tracked", "other": null}),
            ),
            (
                &["dir2/file2.txt"],
                json!({"path": "dir2/file2.txt", "reason": "tracked", "other": null}),
            ),
            (
                &["target/debug"],
                json!({"path": "target/debug", "reason": "overlaps", "other": "target"}),
            ),
            (
                &["dir1"],
                json!({"path": "dir1", "reason": "overlaps", "other": "dir1/out"}),
            ),
            (
                &[".urd"],
                json!({"path": ".urd", "reason": "reserved", "other": null}),
            ),
        ];
        for (path, details) in cases {
            let mut line = vec!["redirect", "add", "--json"];
            line.extend_from_slice(path);
            let ran = urd(&env, &v, &vars, &line).await;
            assert_eq!(refused(&ran), details, "{ran:?}");
        }
        let at = v.clone();
        blocking(move || {
            fs::create_dir(at.join("mine")).unwrap();
            fs::write(at.join("mine").join("notes.txt"), b"mine\n").unwrap();
        })
        .await;
        let ran = urd(&env, &v, &vars, &["redirect", "add", "mine", "--json"]).await;
        assert_eq!(
            refused(&ran),
            json!({"path": "mine", "reason": "untracked", "other": null})
        );
        let text = urd(&env, &v, &vars, &["redirect", "add", "mine"]).await;
        assert!(text.err.contains("mine"), "{text:?}");
        for path in ["../elsewhere", "."] {
            let ran = urd(&env, &v, &vars, &["redirect", "add", path, "--json"]).await;
            failed(&ran, "usage", Exit::Error);
        }
        let ran = urd(&env, &v, &vars, &["redirect", "remove", "dir3", "--json"]).await;
        assert_eq!(
            refused(&ran),
            json!({"path": "dir3", "reason": "not-redirected", "other": null})
        );

        // Added again, it is kept as it is.
        let kept = doc(&ok(&env, &v, &vars, &["redirect", "add", "target", "--json"]).await);
        assert_eq!(kept["action"], "kept", "{kept}");

        // Removed: the link goes, the folder stays, unless discarded.
        let gone = doc(&ok(
            &env,
            &v,
            &vars,
            &["redirect", "remove", "dir1/out", "--json"],
        )
        .await);
        assert_eq!(
            gone,
            json!({
                "schema": "urd.redirect.v1",
                "action": "removed",
                "path": "dir1/out",
                "folder": out.display().to_string(),
                "discarded": false,
            })
        );
        assert!(out.join("log").exists());
        let line = ["redirect", "remove", "target", "--discard"];
        let text = ok(&env, &v, &vars, &line).await;
        assert_eq!(
            text,
            format!(
                "target is no longer redirected; its folder {} is removed\n",
                target.display()
            )
        );
        assert!(!target.exists());
        let at = v.clone();
        let shown = blocking(move || fs::symlink_metadata(at.join("target")).is_err()).await;
        assert!(shown, "the link is gone");
        let listed = doc(&ok(&env, &v, &vars, &["redirect", "list", "--json"]).await);
        assert_eq!(listed["redirections"], json!([]), "{listed}");
        assert_eq!(
            ok(&env, &v, &vars, &["redirect", "list"]).await,
            "no redirections\n"
        );

        // An unmount takes the folders of the working copy.
        ok(&env, &v, &vars, &["redirect", "add", "target"]).await;
        let at = v.clone();
        blocking(move || fs::write(at.join("target").join("x"), b"x").unwrap()).await;
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        assert!(!is_mounted(&v));
        assert!(!folders.exists());
        daemon.stop().await;
    });
}

#[test]
fn a_working_copy_its_daemon_could_not_mount_is_redirected_and_shows_the_link_once_mounted() {
    on_mounts("redirect-unmounted", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 3).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        ok(&env, &root, &vars, &["clone", &server.url(), "v"]).await;
        let v = root.join("v");
        let id = workspace_of(&v).await;
        let target = node.join("redirections").join(&id).join("target");

        // Its daemon keeps it, and can't mount it: its record names no tree.
        daemon.stop().await;
        let record = node.join("workspaces").join(&id).join("record.json");
        let kept: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        let mut broken = kept.clone();
        broken["root_tree"] = Value::from("no id");
        fs::write(&record, serde_json::to_vec_pretty(&broken).unwrap()).unwrap();
        let daemon = mounting(&env, &node, &vars).await;
        assert!(!kept_at(&env, &node, &v).await.mounted);
        assert!(!is_mounted(&v));
        let ran = urd(&env, &v, &vars, &["status", "--json"]).await;
        failed(&ran, "not-mounted", Exit::Error);

        // From its folder, its paths are redirected all the same: in the daemon's record.
        let added = doc(&ok(&env, &v, &vars, &["redirect", "add", "target", "--json"]).await);
        assert_eq!(
            added,
            json!({
                "schema": "urd.redirect.v1",
                "action": "added",
                "path": "target",
                "folder": target.display().to_string(),
                "discarded": false,
            })
        );
        assert!(!target.exists(), "made when it mounts");
        let text = ok(&env, &v, &vars, &["redirect", "add", "out"]).await;
        let out = node.join("redirections").join(&id).join("out");
        assert_eq!(
            text,
            format!(
                "redirected out: a link to {}, once the working copy is mounted\n",
                out.display()
            )
        );
        let kept_again = doc(&ok(&env, &v, &vars, &["redirect", "add", "target", "--json"]).await);
        assert_eq!(kept_again["action"], "kept", "{kept_again}");
        let ran = urd(
            &env,
            &v,
            &vars,
            &["redirect", "add", "target/debug", "--json"],
        )
        .await;
        assert_eq!(
            refused(&ran),
            json!({"path": "target/debug", "reason": "overlaps", "other": "target"})
        );
        let ran = urd(&env, &v, &vars, &["redirect", "add", ".urd", "--json"]).await;
        assert_eq!(
            refused(&ran),
            json!({"path": ".urd", "reason": "reserved", "other": null})
        );
        let gone = doc(&ok(&env, &v, &vars, &["redirect", "remove", "out", "--json"]).await);
        assert_eq!(gone["action"], "removed", "{gone}");
        let listed = doc(&ok(&env, &v, &vars, &["redirect", "list", "--json"]).await);
        assert_eq!(
            listed["redirections"],
            json!([{"path": "target", "folder": target.display().to_string()}]),
            "{listed}"
        );
        let held: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(held["redirections"], json!(["target"]), "{held}");

        // Once its record names its tree again, the daemon mounts it, with the link.
        daemon.stop().await;
        let mut mended = held;
        mended["root_tree"] = kept["root_tree"].clone();
        fs::write(&record, serde_json::to_vec_pretty(&mended).unwrap()).unwrap();
        let daemon = mounting(&env, &node, &vars).await;
        up(&env, &node, &v).await;
        assert!(target.is_dir());
        let at = v.clone();
        let pointed = blocking(move || {
            fs::write(at.join("target").join("built"), b"built\n").unwrap();
            fs::read_link(at.join("target")).unwrap()
        })
        .await;
        assert_eq!(pointed, target);
        assert_eq!(fs::read(target.join("built")).unwrap(), b"built\n");
        let status = doc(&ok(&env, &v, &vars, &["status", "--json"]).await);
        assert_eq!(status["changes"], json!([]), "{status}");
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        assert!(!is_mounted(&v));
        daemon.stop().await;
    });
}
