//! A build in a user-namespace sandbox (bubblewrap, `unshare -r`), the working copy bound
//! into it: the sandbox's root is the user, so the mount needs nothing more.

use std::fs;
use std::process::Command;

use urd_node::mount::ServeOptions;
use urd_vfs::MemSource;

use crate::support::{BaseItem, Place, Scratch, build, can_mount, kept, one_at_a_time, runtime};

/// A "build": reads the sources, writes outputs beside them, renames one over another,
/// lists, and removes what it no longer needs.
const BUILD: &str = r#"set -eu
cd "$1"
mkdir -p out
for f in src/*.c; do
  name=$(basename "$f" .c)
  { echo "// built from $f"; cat "$f"; } > "out/$name.o.tmp"
  mv "out/$name.o.tmp" "out/$name.o"
done
cat out/*.o > out/program
chmod +x out/program
ls out > out/list
rm out/list
test "$(id -u)" = 0
echo done
"#;

/// The sandboxes this machine runs: each a program and the arguments that bind the folder
/// `{top}` at `/work` and run `sh -c` in it.
fn sandboxes() -> Vec<(&'static str, Vec<String>)> {
    let mut found = Vec::new();
    let runs = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success())
    };
    if runs(
        "bwrap",
        &[
            "--ro-bind",
            "/",
            "/",
            "--unshare-user",
            "--uid",
            "0",
            "true",
        ],
    ) {
        found.push(("bwrap", Vec::new()));
    }
    if runs("unshare", &["-r", "-m", "true"]) {
        found.push(("unshare", Vec::new()));
    }
    found
}

#[test]
fn a_build_runs_in_a_user_namespace_sandbox_with_the_working_copy_bound_in() {
    if !can_mount() {
        return;
    }
    let sandboxes = sandboxes();
    if sandboxes.is_empty() {
        assert!(
            std::env::var_os("URD_SANDBOX_TESTS").is_none_or(|v| v != "required"),
            "sandbox tests are required, but neither bwrap nor unshare -r runs here"
        );
        eprintln!("skipped: neither bwrap nor unshare -r runs here");
        return;
    }
    let _one = one_at_a_time();
    for (sandbox, _) in sandboxes {
        let scratch = Scratch::new("sandbox");
        let kept = kept(&[
            (
                "src/a.c".to_owned(),
                BaseItem::File {
                    exec: false,
                    data: b"int a(void) { return 1; }\n".to_vec(),
                },
            ),
            (
                "src/b.c".to_owned(),
                BaseItem::File {
                    exec: false,
                    data: b"int b(void) { return 2; }\n".to_vec(),
                },
            ),
        ]);
        let source = MemSource::new();
        let base = build(&source, &kept);
        let place = Place::new(&scratch.path("state"), source, base);
        let top = scratch.path("top");
        let rt = runtime();
        let served = rt.block_on(place.serve(&top, ServeOptions::default()));
        let work = scratch.path("work");
        fs::create_dir_all(&work).unwrap();
        let script = scratch.path("build.sh");
        fs::write(&script, BUILD).unwrap();
        let output = match sandbox {
            "bwrap" => Command::new("bwrap")
                .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
                .arg("--bind")
                .arg(&top)
                .arg("/work")
                .args(["--unshare-user", "--uid", "0", "--gid", "0", "--", "sh"])
                .arg(&script)
                .arg("/work")
                .output()
                .unwrap(),
            _ => Command::new("unshare")
                .args(["-r", "-m", "--", "sh", "-c"])
                .arg(r#"mount --bind "$1" "$2" && sh "$3" "$2""#)
                .arg("sandbox")
                .arg(&top)
                .arg(&work)
                .arg(&script)
                .output()
                .unwrap(),
        };
        assert!(
            output.status.success(),
            "{sandbox}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("done"));
        let program = fs::read_to_string(top.join("out/program")).unwrap();
        assert!(program.contains("// built from src/a.c"), "{program}");
        assert!(program.contains("return 2;"), "{program}");
        assert!(!top.join("out/list").exists());
        let status = rt.block_on(served.vfs().status()).unwrap();
        let changed: Vec<&str> = status.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(changed, ["out/a.o", "out/b.o", "out/program"], "{sandbox}");
        rt.block_on(served.unmount()).unwrap();
    }
}
