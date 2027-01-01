//! The files of the cluster: written, read back, private where they hold a key.

use urd_ca::store::REVOKED_FILE;
use urd_ca::{Authority, Files, NodeFile, Roles, Serial, StoreError};
use urd_env::{Env, RealEnv};

use crate::{Scratch, identity, node, run};

fn roles(text: &str) -> Roles {
    text.parse().unwrap()
}

#[test]
fn the_authority_reads_back_from_its_files() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    run(async {
        assert!(files.authority().await.unwrap().is_none());
        files.make_authority(&authority).await.unwrap();
        let read = files.authority().await.unwrap().unwrap();
        assert_eq!(read.fingerprint(), authority.fingerprint());
        assert_eq!(
            files.authority_cert().await.unwrap().as_ref(),
            Some(authority.cert())
        );
        let again = Authority::generate(&env).unwrap();
        assert!(matches!(
            files.make_authority(&again).await,
            Err(StoreError::Exists { .. })
        ));
        assert_eq!(
            files.authority().await.unwrap().unwrap().fingerprint(),
            authority.fingerprint(),
            "the first authority stays"
        );
    });
}

#[test]
fn the_node_file_reads_back_as_it_was_written() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let identity = identity(&env, &authority, 7, roles("meta"));
    let (cert, validity, peer) = (
        identity.cert().clone(),
        identity.validity(),
        identity.peer().clone(),
    );
    run(async {
        assert!(files.node().await.unwrap().is_none());
        files
            .write_node(&NodeFile {
                identity,
                authority: "10.0.0.1:7702".to_owned(),
                authority_node: Some(node(1)),
            })
            .await
            .unwrap();
        let read = files.node().await.unwrap().unwrap();
        assert_eq!(read.authority, "10.0.0.1:7702");
        assert_eq!(read.authority_node, Some(node(1)));
        assert_eq!(read.identity.cert(), &cert);
        assert_eq!(read.identity.validity(), validity);
        assert_eq!(read.identity.peer(), &peer);
    });
}

#[cfg(unix)]
#[test]
fn the_files_of_keys_are_private() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use urd_ca::store::{AUTHORITY_CERT, AUTHORITY_DIR, AUTHORITY_KEY, NODE_FILE};

    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let identity = identity(&env, &authority, 7, roles("meta"));
    run(async {
        files.make_authority(&authority).await.unwrap();
        files
            .write_node(&NodeFile {
                identity,
                authority: String::new(),
                authority_node: None,
            })
            .await
            .unwrap();
        files
            .tokens(authority.fingerprint())
            .mint(roles("meta"), Duration::from_hours(1))
            .await
            .unwrap();
    });
    let mode = |path: &std::path::Path| {
        #[allow(
            clippy::disallowed_methods,
            reason = "the test reads the modes the code set"
        )]
        let metadata = std::fs::metadata(path).unwrap();
        metadata.permissions().mode() & 0o777
    };
    let cluster = files.dir();
    assert_eq!(mode(cluster), 0o700, "the cluster's directory");
    assert_eq!(mode(&cluster.join(AUTHORITY_DIR)), 0o700);
    assert_eq!(mode(&cluster.join(AUTHORITY_DIR).join("tokens")), 0o700);
    assert_eq!(
        mode(&cluster.join(AUTHORITY_DIR).join(AUTHORITY_KEY)),
        0o600
    );
    assert_eq!(mode(&cluster.join(NODE_FILE)), 0o600);
    #[allow(
        clippy::disallowed_methods,
        reason = "the test lists the records the code wrote"
    )]
    for entry in std::fs::read_dir(cluster.join(AUTHORITY_DIR).join("tokens")).unwrap() {
        assert_eq!(mode(&entry.unwrap().path()), 0o600, "a token's record");
    }
    assert_eq!(mode(&cluster.join(AUTHORITY_CERT)) & 0o600, 0o600);
}

#[test]
fn a_revoked_serial_is_added_once() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env, &scratch.dir);
    let serial: Serial = "0102".parse().unwrap();
    run(async {
        assert!(files.revoked().await.unwrap().is_empty());
        let added = files
            .revoke(vec![(serial.clone(), "node 1".to_owned())])
            .await
            .unwrap();
        assert_eq!(added, 1);
        let again = files
            .revoke(vec![(serial.clone(), "node 1".to_owned())])
            .await
            .unwrap();
        assert_eq!(again, 0);
        let revoked = files.revoked().await.unwrap();
        assert!(revoked.contains(&serial));
        assert_eq!(revoked.len(), 1);
    });
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads the list the code wrote"
    )]
    let text = std::fs::read_to_string(scratch.dir.join("cluster").join(REVOKED_FILE)).unwrap();
    assert!(text.starts_with("# Revoked certificates"), "{text}");
    assert!(text.contains("0102  # node 1\n"), "{text}");
}

#[test]
fn a_node_is_held_while_a_certificate_of_it_holds_and_is_not_revoked() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let key = urd_ca::SecretKey::generate(&env).unwrap();
    let validity = urd_ca::Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    let issued = authority
        .issue(&env, node(9), roles("meta"), &key.public(), validity)
        .unwrap();
    run(async {
        assert!(!files.node_held(node(9), env.now()).await.unwrap());
        files
            .record_issued(&issued, node(9), roles("meta"), "join")
            .await
            .unwrap();
        assert!(files.node_held(node(9), env.now()).await.unwrap());
        assert!(!files.node_held(node(8), env.now()).await.unwrap());
        assert!(
            !files.node_held(node(9), validity.not_after).await.unwrap(),
            "not once it expired"
        );
        let records = files.issued().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].serial, issued.serial);
        assert_eq!(records[0].how, "join");
        files
            .revoke(vec![(issued.serial.clone(), "node 9".to_owned())])
            .await
            .unwrap();
        assert!(
            !files.node_held(node(9), env.now()).await.unwrap(),
            "not once revoked"
        );
    });
}

#[test]
fn a_node_removed_is_written_with_its_serials_and_readmitted_with_them_kept() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let key = urd_ca::SecretKey::generate(&env).unwrap();
    let validity = urd_ca::Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    let issued = authority
        .issue(&env, node(9), roles("meta"), &key.public(), validity)
        .unwrap();
    let (first, second): (Serial, Serial) = ("0a01".parse().unwrap(), "0a02".parse().unwrap());
    run(async {
        files
            .record_issued(&issued, node(9), roles("meta"), "join")
            .await
            .unwrap();
        files
            .revoke(vec![(first.clone(), "another".to_owned())])
            .await
            .unwrap();
        let revoked = files
            .remove_node(node(9), vec![(issued.serial.clone(), "node 9".to_owned())])
            .await
            .unwrap();
        assert_eq!(revoked, 1);
        let list = files.revoked().await.unwrap();
        assert!(list.contains_node(node(9)));
        assert!(list.contains(&issued.serial) && list.contains(&first));
        assert!(!files.node_held(node(9), env.now()).await.unwrap());
        // Removed again: nothing new.
        assert_eq!(files.remove_node(node(9), vec![]).await.unwrap(), 0);
        // Back with a new join: the node is taken out of the list, every serial of it kept.
        assert!(
            files
                .readmit_node(node(9), vec![(second.clone(), "node 9".to_owned())])
                .await
                .unwrap()
        );
        let list = files.revoked().await.unwrap();
        assert!(!list.contains_node(node(9)));
        assert!(list.contains(&issued.serial) && list.contains(&first) && list.contains(&second));
        assert!(
            !files.readmit_node(node(9), vec![]).await.unwrap(),
            "it was not removed any more"
        );
    });
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads the list the code wrote"
    )]
    let text = std::fs::read_to_string(scratch.dir.join("cluster").join(REVOKED_FILE)).unwrap();
    assert!(text.starts_with("# Revoked certificates"), "{text}");
    assert!(!text.contains("node 0000000000000009 "), "{text}");
}
