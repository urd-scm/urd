//! What the engine keeps of each content beside it: the info of its size and its git blob
//! id, and the alias from that id. Written when contents are put, every content, then every
//! info, then every alias, each step joined over the call, and nothing written the second
//! time; read through the interface, healed where a content without them is met; and a
//! creation that takes each size from the info, reading no content.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::stores::{Counting, InFlight, Ordered, Written};
use common::{Clock, Repo, changes, changeset, content, default_ws, encoded, refusal, run, write};
use urd_derive::{
    ContentError, ContentInfo, INFO_PREFIX, alias_key, blob_content, content_info, encode_alias,
    info_key,
};
use urd_engine::{Damage, Engine, Error, MAX_ITEMS, Oid, Refusal, RepoApi};
use urd_meta::MemMeta;
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};

/// Contents of a few sizes: one empty, one past a piece of the one pass.
fn some_contents() -> Vec<Vec<u8>> {
    vec![
        content(1),
        Vec::new(),
        b"hello\n".to_vec(),
        vec![7; 100_000],
    ]
}

fn git_of(bytes: &[u8]) -> Oid {
    ContentInfo::of(bytes).1.git.unwrap()
}

/// The engine over a store `objects` and a metadata store in memory.
async fn engine_over<O: ObjectBackend>(objects: O) -> Engine<Clock, O, MemMeta> {
    Engine::init(Clock::new(), objects, MemMeta::new())
        .await
        .unwrap()
        .0
}

/// Creates `made` on the default workspace, at its version.
async fn create<A: RepoApi>(engine: &A, made: &Changeset) -> Result<ChangesetId, Error> {
    let version = engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    engine
        .create_changesets(&default_ws(), vec![made.to_bytes()], version)
        .await
        .map(|created| created.head)
}

#[test]
fn put_contents_writes_the_info_and_the_alias_of_each_content() {
    run(async {
        let repo = Repo::new().await;
        let contents = some_contents();
        let ids = repo.engine.put_contents(contents.clone()).await.unwrap();
        for (bytes, id) in contents.iter().zip(&ids) {
            let (expected, info) = ContentInfo::of(bytes);
            assert_eq!(*id, expected);
            assert_eq!(content_info(&repo.objects, *id).await.unwrap(), Some(info));
            assert_eq!(
                blob_content(&repo.objects, git_of(bytes)).await.unwrap(),
                Some(*id)
            );
        }
    });
}

#[test]
fn the_writes_of_a_call_are_its_contents_then_their_infos_then_their_aliases() {
    run(async {
        let objects = Ordered::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let contents: Vec<_> = (0..50).map(content).collect();
        let ids = engine.put_contents(contents.clone()).await.unwrap();
        let log = objects.take();
        let objects_put: Vec<_> = ids.iter().map(|id| Written::Object(id.hash())).collect();
        let infos: Vec<_> = ids
            .iter()
            .map(|id| Written::Record(info_key(*id)))
            .collect();
        let aliases: Vec<_> = contents
            .iter()
            .map(|bytes| Written::Record(alias_key(git_of(bytes))))
            .collect();
        assert_eq!(log.len(), 150, "{log:?}");
        // Each step is whole before the next starts, in the order of the call.
        assert_eq!(log[..50], objects_put[..]);
        assert_eq!(log[50..100], infos[..]);
        assert_eq!(log[100..], aliases[..]);
    });
}

#[test]
fn the_records_of_one_call_are_written_together() {
    run(async {
        let objects = InFlight::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let contents: Vec<_> = (0..100).map(content).collect();
        engine.put_contents(contents).await.unwrap();
        assert_eq!(objects.take_most(), 100);
        assert_eq!(objects.take_most_records(), 100);
    });
}

#[test]
fn contents_put_again_are_found_with_their_records_and_nothing_is_written() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let contents: Vec<_> = (0..20).map(content).collect();
        let ids = engine.put_contents(contents.clone()).await.unwrap();
        let first = objects.take();
        assert_eq!((first.puts.len(), first.set_records.len()), (20, 40));
        assert_eq!(engine.put_contents(contents).await.unwrap(), ids);
        let again = objects.take();
        // Each info and each alias read; no content read, nothing written.
        assert_eq!(again.puts, []);
        assert_eq!(again.set_records, Vec::<Vec<u8>>::new());
        assert_eq!(again.records.len(), 40);
        assert_eq!(again.gets, []);
    });
}

#[test]
fn the_infos_of_contents_come_from_their_records_and_none_for_contents_not_held() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let contents = some_contents();
        let ids = engine.put_contents(contents.clone()).await.unwrap();
        let missing = ContentId::of(b"never put");
        objects.take();
        let asked = [ids[3], missing, ids[0], ids[1], ids[3]];
        let found = engine.content_infos(&asked).await.unwrap();
        let info = |i: usize| Some(ContentInfo::of(&contents[i]).1);
        assert_eq!(found, [info(3), None, info(0), info(1), info(3)]);
        // No content read: the missing one is looked for, and is not there.
        let log = objects.take();
        assert_eq!(log.gets_of(ObjectType::Content), 0, "{log:?}");
        assert_eq!(log.set_records, Vec::<Vec<u8>>::new());
        assert_eq!(engine.content_infos(&[]).await.unwrap(), []);
    });
}

#[test]
fn the_contents_of_git_blob_ids_come_from_their_aliases() {
    run(async {
        let repo = Repo::new().await;
        let contents = some_contents();
        let ids = repo.engine.put_contents(contents.clone()).await.unwrap();
        let unknown = git_of(b"never put");
        let asked = [git_of(&contents[2]), unknown, git_of(&contents[0])];
        assert_eq!(
            repo.engine.contents_of_git_blobs(&asked).await.unwrap(),
            [Some(ids[2]), None, Some(ids[0])]
        );
        assert_eq!(repo.engine.contents_of_git_blobs(&[]).await.unwrap(), []);
    });
}

#[test]
fn the_two_reads_take_at_most_1024_ids() {
    run(async {
        let repo = Repo::new().await;
        let ids = vec![ContentId::of(b"x"); MAX_ITEMS];
        assert_eq!(repo.engine.content_infos(&ids).await.unwrap().len(), 1024);
        let past = vec![ContentId::of(b"x"); MAX_ITEMS + 1];
        let too_many = Refusal::TooManyItems {
            count: 1025,
            max: 1024,
        };
        assert_eq!(
            refusal(repo.engine.content_infos(&past).await),
            too_many.clone()
        );
        let blobs = vec![git_of(b"x"); MAX_ITEMS];
        assert_eq!(
            repo.engine
                .contents_of_git_blobs(&blobs)
                .await
                .unwrap()
                .len(),
            1024
        );
        let past = vec![git_of(b"x"); MAX_ITEMS + 1];
        assert_eq!(
            refusal(repo.engine.contents_of_git_blobs(&past).await),
            too_many
        );
    });
}

#[test]
fn a_content_stored_without_its_info_is_healed_by_a_read_of_its_info() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let bytes = vec![3; 70_000];
        let (id, info) = ContentInfo::of(&bytes);
        // Straight into the store: what a crash between the content and its info leaves.
        objects.inner.put_content(bytes.clone()).await.unwrap();
        assert_eq!(
            engine
                .contents_of_git_blobs(&[info.git.unwrap()])
                .await
                .unwrap(),
            [None]
        );
        objects.take();
        // Named twice in one call, it is healed once.
        assert_eq!(
            engine.content_infos(&[id, id]).await.unwrap(),
            [Some(info), Some(info)]
        );
        let log = objects.take();
        assert_eq!(log.gets_of(ObjectType::Content), 1);
        assert_eq!(
            log.set_records,
            [info_key(id), alias_key(info.git.unwrap())]
        );
        assert_eq!(
            engine
                .contents_of_git_blobs(&[info.git.unwrap()])
                .await
                .unwrap(),
            [Some(id)]
        );
        // Healed, it is not read again.
        assert_eq!(engine.content_infos(&[id]).await.unwrap(), [Some(info)]);
        let log = objects.take();
        assert_eq!(log.gets_of(ObjectType::Content), 0);
        assert_eq!(log.set_records, Vec::<Vec<u8>>::new());
    });
}

#[test]
fn a_creation_takes_each_size_from_the_info_and_reads_no_content() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let contents = some_contents();
        engine.put_contents(contents.clone()).await.unwrap();
        let made = changeset(
            &[],
            changes([
                ("a", write(&contents[0])),
                ("b", write(&contents[1])),
                ("c/d", write(&contents[2])),
                ("c/e", write(&contents[3])),
                ("f", write(&contents[3])),
            ]),
            1,
        );
        objects.take();
        create(&engine, &made).await.unwrap();
        let log = objects.take();
        assert_eq!(log.gets_of(ObjectType::Content), 0, "{log:?}");
        // One info for each content, once: two files name the same.
        assert_eq!(log.records_of(INFO_PREFIX), 4, "{log:?}");
    });
}

#[test]
fn a_creation_that_names_a_content_without_info_heals_it_and_the_next_reads_no_content() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let bytes = content(7);
        let (id, info) = ContentInfo::of(&bytes);
        objects.inner.put_content(bytes.clone()).await.unwrap();
        objects.take();

        let first = changeset(&[], changes([("f", write(&bytes))]), 1);
        let first_id = create(&engine, &first).await.unwrap();
        assert_eq!(first_id, encoded(&first).1);
        let log = objects.take();
        // Read once, whole, to learn its size; its info and its alias written.
        assert_eq!(log.gets_of(ObjectType::Content), 1, "{log:?}");
        assert_eq!(content_info(&objects.inner, id).await.unwrap(), Some(info));
        assert_eq!(
            blob_content(&objects.inner, info.git.unwrap())
                .await
                .unwrap(),
            Some(id)
        );

        let second = changeset(&[first_id], changes([("g", write(&bytes))]), 2);
        create(&engine, &second).await.unwrap();
        let log = objects.take();
        assert_eq!(log.gets_of(ObjectType::Content), 0, "{log:?}");
        assert_eq!(log.records_of(INFO_PREFIX), 1, "{log:?}");
    });
}

#[test]
fn a_damaged_info_is_damage_for_a_creation_and_for_a_read() {
    run(async {
        let repo = Repo::new().await;
        let bytes = content(1);
        let id = repo.objects.put_content(bytes.clone()).await.unwrap();
        repo.objects
            .set_record(info_key(id), vec![0xff])
            .await
            .unwrap();
        let made = changeset(&[], changes([("f", write(&bytes))]), 1);
        let damaged = |error: Error| match error {
            Error::Damaged(damage) => match *damage {
                Damage::Content(ContentError::Record(record)) => {
                    assert_eq!(record.key, info_key(id));
                }
                other => panic!("other damage: {other:?}"),
            },
            other => panic!("not damage: {other:?}"),
        };
        damaged(create(&repo.engine, &made).await.unwrap_err());
        damaged(repo.engine.content_infos(&[id]).await.unwrap_err());
        damaged(repo.engine.put_contents(vec![bytes]).await.unwrap_err());
    });
}

#[test]
fn a_content_whose_git_id_another_holds_is_stored_with_its_info_and_can_be_named() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let engine = engine_over(objects.clone()).await;
        let holder = engine
            .put_contents(vec![b"other\n".to_vec()])
            .await
            .unwrap()[0];
        let bytes = b"hello\n".to_vec();
        let (id, info) = ContentInfo::of(&bytes);
        let blob = info.git.unwrap();
        // As a second content with the same git id would find it.
        objects
            .inner
            .set_record(alias_key(blob), encode_alias(holder))
            .await
            .unwrap();
        // The put succeeds, with the content and its info, the alias left to the other; put
        // again, it writes nothing, and succeeds again: a file of these bytes can be
        // committed.
        let others = [b"third\n".to_vec(), bytes.clone()];
        let put = engine.put_contents(others.to_vec()).await.unwrap();
        assert_eq!(put[1], id);
        objects.take();
        assert_eq!(
            engine.put_contents(vec![bytes.clone()]).await.unwrap(),
            [id]
        );
        assert_eq!(objects.take().set_records, Vec::<Vec<u8>>::new());
        // The other content of the call has its alias.
        assert_eq!(
            engine
                .contents_of_git_blobs(&[git_of(&others[0])])
                .await
                .unwrap(),
            [Some(put[0])]
        );
        assert_eq!(engine.has_contents(&[id]).await.unwrap(), [true]);
        assert_eq!(engine.content_infos(&[id]).await.unwrap(), [Some(info)]);
        assert_eq!(
            engine.contents_of_git_blobs(&[blob]).await.unwrap(),
            [Some(holder)]
        );
        // A changeset may name it.
        let made = changeset(&[], changes([("f", write(&bytes))]), 1);
        create(&engine, &made).await.unwrap();
    });
}
