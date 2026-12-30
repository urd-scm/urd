//! Agents beside their person: a changeset's provenance that names a model must name it
//! exactly, or the changeset is refused; an attestation keeps the agent that made it, so that
//! a person and each of their agents keep one each; one written before agents reads as the
//! person's.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::{
    MemEngine, Repo, changes, changeset, content, default_ws, encoded, put_all, refusal, refused,
    run, write,
};
use urd_engine::state::{attestation_key, decode_attestation, encode_attestation};
use urd_engine::{About, Attestation, AttestationKind, ChangesetRefusal, RepoApi, Subject};
use urd_types::agent::{Agent, AgentError, AgentId, AgentPart, AgentProblem, AgentProgram, Model};
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, Provenance};
use urd_types::id::ChangesetId;

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

/// An agent of `model`, with the id `id` if given and no program.
fn agent(model: &str, id: Option<&str>) -> Agent {
    Agent {
        model: Model::new(model).unwrap(),
        id: id.map(|id| AgentId::new(id).unwrap()),
        program: None,
    }
}

/// A changeset of the file `a` on no parent, with `provenance`.
fn with_provenance(provenance: Option<Provenance>) -> Changeset {
    let mut made = changeset(&[], changes([("a", write(&content(1)))]), 1);
    made.provenance = provenance;
    made
}

/// The version of the default workspace.
async fn version(engine: &MemEngine) -> u64 {
    engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version
}

/// A provenance of the model `model` and the program `program`, nothing else.
fn provenance(model: &str, program: &str) -> Provenance {
    Provenance {
        agent: program.to_owned(),
        model: Some(model.to_owned()),
        session: None,
        on_behalf_of: None,
        transcript: None,
        extra: BTreeMap::new(),
    }
}

#[test]
fn a_changeset_whose_provenance_names_a_model_wrongly_is_refused_naming_the_part() {
    run(async {
        let repo = Repo::new().await;
        put_all(&repo.engine, &[content(1)]).await;
        for (model, program, part, problem) in [
            (
                "acme,large",
                "unknown",
                AgentPart::Version,
                AgentProblem::Missing,
            ),
            ("acme", "unknown", AgentPart::Family, AgentProblem::Missing),
            (
                "Acme,large,2",
                "unknown",
                AgentPart::Provider,
                AgentProblem::Char('A'),
            ),
            (
                "acme,large,v2",
                "unknown",
                AgentPart::Version,
                AgentProblem::Version,
            ),
            (
                "acme,large,2",
                "a b",
                AgentPart::Program,
                AgentProblem::Char(' '),
            ),
        ] {
            let bad = with_provenance(Some(provenance(model, program)));
            let (bytes, id) = encoded(&bad);
            let at = version(&repo.engine).await;
            let result = repo
                .engine
                .create_changesets(&default_ws(), vec![bytes], at)
                .await;
            let why = ChangesetRefusal::BadProvenance(AgentError { part, problem });
            assert_eq!(refusal(result), refused(0, id, why), "{model}");
        }
        // A session that is not an agent's id.
        let mut bad = provenance("acme,large,2", "unknown");
        bad.session = Some("two words".to_owned());
        let (bytes, id) = encoded(&with_provenance(Some(bad)));
        let at = version(&repo.engine).await;
        let result = repo
            .engine
            .create_changesets(&default_ws(), vec![bytes], at)
            .await;
        let why = ChangesetRefusal::BadProvenance(AgentError {
            part: AgentPart::Id,
            problem: AgentProblem::Char(' '),
        });
        assert_eq!(refusal(result), refused(0, id, why));
    });
}

#[test]
fn a_changeset_of_an_agent_or_of_no_agent_is_made_with_its_provenance() {
    run(async {
        let repo = Repo::new().await;
        put_all(&repo.engine, &[content(1)]).await;
        let full = Agent {
            model: Model::new("acme,large,2.1-preview").unwrap(),
            id: Some(AgentId::new("7f3a").unwrap()),
            program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
        };
        let mut parent: Option<ChangesetId> = None;
        let mut no_model = provenance("x", "some tool, any text");
        no_model.model = None;
        for given in [
            Some(full.provenance()),
            Some(agent("acme,large,2", None).provenance()),
            Some(no_model),
            None,
        ] {
            let mut made = with_provenance(given.clone());
            made.parents = parent.into_iter().collect();
            made.message = format!("{given:?}");
            let (bytes, id) = encoded(&made);
            let at = version(&repo.engine).await;
            repo.engine
                .create_changesets(&default_ws(), vec![bytes], at)
                .await
                .unwrap();
            let read = repo.engine.changesets(&[id]).await.unwrap().remove(0);
            assert_eq!(read.unwrap().provenance, given);
            parent = Some(id);
        }
    });
}

/// A changeset made known in `repo`: its id.
async fn known(repo: &Repo) -> ChangesetId {
    put_all(&repo.engine, &[content(1)]).await;
    let (bytes, id) = encoded(&with_provenance(None));
    repo.engine.put_changesets(vec![bytes]).await.unwrap();
    id
}

#[test]
fn an_attestation_keeps_the_agent_that_made_it_beside_its_person() {
    run(async {
        let repo = Repo::new().await;
        let id = known(&repo).await;
        let ada = repo.engine.clone().acting_for("ada");
        let full = Agent {
            program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
            ..agent("acme,large,2.1", Some("7f3a"))
        };
        let made = ada
            .attest(
                id,
                About::Change,
                &kind("approval"),
                None,
                None,
                Some(&full),
            )
            .await
            .unwrap();
        assert_eq!(made.by, "ada");
        assert_eq!(made.agent, Some(full.clone()));
        let listed = repo.engine.attestations(id).await.unwrap();
        assert_eq!(listed.of_change, vec![made.clone()]);

        // Its key: the person's, then the byte 0, the model, the byte 0 and the id.
        let key = attestation_key(&made.subject, &made.kind, "ada", Some(&full));
        let person = attestation_key(&made.subject, &made.kind, "ada", None);
        assert_eq!(key, [&person[..], b"\0acme,large,2.1\x007f3a"].concat());
        let no_id = agent("acme,large,2.1", None);
        assert_eq!(
            attestation_key(&made.subject, &made.kind, "ada", Some(&no_id)),
            [&person[..], b"\0acme,large,2.1"].concat()
        );
        let bytes = encode_attestation(&made);
        assert_eq!(decode_attestation(&key, &bytes).unwrap(), made);
    });
}

#[test]
fn a_person_and_each_identity_of_their_agents_keep_one_attestation_each() {
    run(async {
        let repo = Repo::new().await;
        let id = known(&repo).await;
        let ada = repo.engine.clone().acting_for("ada");
        let approval = kind("approval");
        let attest = |agent: Option<Agent>| {
            let ada = ada.clone();
            let approval = approval.clone();
            async move {
                ada.attest(id, About::Change, &approval, None, None, agent.as_ref())
                    .await
                    .unwrap()
            }
        };
        attest(None).await;
        attest(Some(agent("acme,large,2.1", Some("one")))).await;
        attest(Some(agent("acme,large,2.1", Some("two")))).await;
        // The same model with no id, twice: one identity, made again.
        attest(Some(agent("acme,large,2.1", None))).await;
        attest(Some(agent("acme,large,2.1", None))).await;
        // Another program, same model and id: the same identity, made again.
        attest(Some(Agent {
            program: Some(AgentProgram::new("other/1").unwrap()),
            ..agent("acme,large,2.1", Some("one"))
        }))
        .await;
        let listed = repo.engine.attestations(id).await.unwrap().of_change;
        let identities: Vec<(String, Option<String>, Option<String>)> = listed
            .iter()
            .map(|made| {
                (
                    made.by.clone(),
                    made.agent.as_ref().map(|a| a.model.to_string()),
                    made.agent
                        .as_ref()
                        .and_then(|a| a.id.as_ref().map(ToString::to_string)),
                )
            })
            .collect();
        let model = || Some("acme,large,2.1".to_owned());
        assert_eq!(
            identities,
            vec![
                ("ada".to_owned(), None, None),
                ("ada".to_owned(), model(), None),
                ("ada".to_owned(), model(), Some("one".to_owned())),
                ("ada".to_owned(), model(), Some("two".to_owned())),
            ]
        );
        assert_eq!(
            listed[2]
                .agent
                .as_ref()
                .unwrap()
                .program
                .as_ref()
                .unwrap()
                .as_str(),
            "other/1"
        );

        // Revoking an agent's leaves the person's and the others'.
        let revoked = ada
            .revoke(
                id,
                About::Change,
                &approval,
                "ada",
                Some(&agent("acme,large,2.1", Some("two"))),
            )
            .await
            .unwrap();
        assert!(revoked.revoked.is_some());
        let listed = repo.engine.attestations(id).await.unwrap().of_change;
        let held: Vec<bool> = listed.iter().map(|made| made.revoked.is_none()).collect();
        assert_eq!(held, [true, true, true, false]);
        // And revoking the person's leaves the agents'.
        ada.revoke(id, About::Change, &approval, "ada", None)
            .await
            .unwrap();
        let listed = repo.engine.attestations(id).await.unwrap().of_change;
        let held: Vec<bool> = listed.iter().map(|made| made.revoked.is_none()).collect();
        assert_eq!(held, [false, true, true, false]);
    });
}

/// The map of an attestation of the change `[1; 32]` by `ada`, as written before agents,
/// with `extra` fields after.
fn written(extra: Vec<(u64, Value)>) -> Vec<u8> {
    let mut fields = vec![
        (0, Value::Unsigned(0)),
        (1, Value::Bytes(vec![1; 32])),
        (2, Value::Text("approval".to_owned())),
        (3, Value::Text("ada".to_owned())),
        (4, Value::Unsigned(5)),
        (9, Value::Bool(true)),
    ];
    fields.extend(extra);
    cbor::encode(&Value::Map(fields)).unwrap()
}

#[test]
fn an_attestation_written_before_agents_reads_as_its_persons_and_agents_decode_strictly() {
    let subject = Subject::Change(urd_types::id::PatchId::from_hash(
        urd_types::Hash::from_bytes([1; 32]),
    ));
    let key = attestation_key(&subject, &kind("approval"), "ada", None);
    let old = decode_attestation(&key, &written(Vec::new())).unwrap();
    assert_eq!(
        old,
        Attestation {
            subject,
            kind: kind("approval"),
            by: "ada".to_owned(),
            made: 5,
            expires: None,
            note: None,
            revoked: None,
            writer: true,
            agent: None,
        }
    );
    // The person's bytes are what they always were.
    assert_eq!(encode_attestation(&old), written(Vec::new()));

    let text = |s: &str| Value::Text(s.to_owned());
    let full = Agent {
        program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
        ..agent("acme,large,2.1", Some("7f3a"))
    };
    let with_agent = Attestation {
        agent: Some(full.clone()),
        ..old.clone()
    };
    let agent_key = attestation_key(&subject, &kind("approval"), "ada", Some(&full));
    let bytes = written(vec![
        (10, text("acme,large,2.1")),
        (11, text("7f3a")),
        (12, text("acme-cli/3.1")),
    ]);
    assert_eq!(encode_attestation(&with_agent), bytes);
    assert_eq!(decode_attestation(&agent_key, &bytes).unwrap(), with_agent);

    // An id or a program without a model, a model that is not one, a bad id: refused.
    for extra in [
        vec![(11, text("7f3a"))],
        vec![(12, text("acme-cli/3.1"))],
        vec![(10, text("acme,large"))],
        vec![(10, text("acme,large,2")), (11, text("a b"))],
        vec![(10, text("acme,large,2")), (12, text(""))],
    ] {
        assert!(
            decode_attestation(&agent_key, &written(extra.clone())).is_err(),
            "{extra:?}"
        );
    }
}
