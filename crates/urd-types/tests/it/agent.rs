//! Specification of `urd_types::agent`: the model an agent names, exactly
//! `provider,family,version`; the patterns of models a rule names, with a minimum version;
//! the agent's id and program; and the provenance of a changeset they make.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cmp::Ordering;

use proptest::prelude::*;
use urd_types::agent::{
    Agent, AgentError, AgentId, AgentPart, AgentProblem, AgentProgram, MAX_AGENT_ID_LEN,
    MAX_MODEL_LEN, MAX_PROGRAM_LEN, Model, ModelPattern, UNKNOWN_PROGRAM,
};
use urd_types::changeset::Provenance;

fn model(text: &str) -> Model {
    Model::new(text).unwrap()
}

fn error(part: AgentPart, problem: AgentProblem) -> AgentError {
    AgentError { part, problem }
}

#[test]
fn a_model_is_its_three_parts() {
    let found = model("acme,large,2.1");
    assert_eq!(found.as_str(), "acme,large,2.1");
    assert_eq!(found.provider(), "acme");
    assert_eq!(found.family(), "large");
    assert_eq!(found.version(), "2.1");
    assert_eq!(found.numbers(), [2, 1]);
    assert_eq!(found.suffix(), None);
    assert_eq!(found.to_string(), "acme,large,2.1");

    // Letters, digits, `.`, `_` and `-` in each part; a version of one number, or with
    // what follows a `-` kept and shown.
    let found = model("example-ai,base_v2.x,10-preview.3");
    assert_eq!(found.provider(), "example-ai");
    assert_eq!(found.family(), "base_v2.x");
    assert_eq!(found.version(), "10-preview.3");
    assert_eq!(found.numbers(), [10]);
    assert_eq!(found.suffix(), Some("preview.3"));
    assert_eq!(model("a,b,0.0.7-x-y").suffix(), Some("x-y"));
    assert_eq!(model("a,b,0.0.7-x-y").numbers(), [0, 0, 7]);
}

#[test]
fn a_part_missing_or_empty_is_named() {
    let missing = |part| error(part, AgentProblem::Missing);
    let empty = |part| error(part, AgentProblem::Empty);
    assert_eq!(Model::new(""), Err(empty(AgentPart::Model)));
    assert_eq!(Model::new("acme"), Err(missing(AgentPart::Family)));
    assert_eq!(Model::new("acme,large"), Err(missing(AgentPart::Version)));
    assert_eq!(Model::new(",large,2.1"), Err(empty(AgentPart::Provider)));
    assert_eq!(Model::new("acme,,2.1"), Err(empty(AgentPart::Family)));
    assert_eq!(Model::new("acme,large,"), Err(empty(AgentPart::Version)));
    assert_eq!(Model::new("acme,"), Err(empty(AgentPart::Family)));
    assert_eq!(
        Model::new("acme,large,2.1,extra"),
        Err(error(AgentPart::Model, AgentProblem::TooManyParts))
    );
}

#[test]
fn a_part_holds_lowercase_letters_digits_dots_underscores_and_dashes() {
    let held = |part, c| error(part, AgentProblem::Char(c));
    assert_eq!(
        Model::new("Acme,large,2.1"),
        Err(held(AgentPart::Provider, 'A'))
    );
    assert_eq!(
        Model::new("acme,Large,2.1"),
        Err(held(AgentPart::Family, 'L'))
    );
    assert_eq!(
        Model::new("acme,large,2.1-Preview"),
        Err(held(AgentPart::Version, 'P'))
    );
    assert_eq!(
        Model::new("acme ,large,2.1"),
        Err(held(AgentPart::Provider, ' '))
    );
    assert_eq!(
        Model::new("acme,lärge,2.1"),
        Err(held(AgentPart::Family, 'ä'))
    );
    assert_eq!(
        Model::new("acme,large,2+1"),
        Err(held(AgentPart::Version, '+'))
    );
    assert_eq!(
        Model::new("acme;large;2.1"),
        Err(held(AgentPart::Provider, ';'))
    );
}

#[test]
fn a_version_starts_with_numbers_separated_by_dots() {
    let bad = Err(error(AgentPart::Version, AgentProblem::Version));
    for version in [
        "v2",
        "2.",
        ".2",
        "2..1",
        "2.1beta",
        "2.1-",
        "-2",
        "02",
        "2.01",
        "x",
        "2_1",
        // Past what a number of 64 bits holds.
        "18446744073709551616",
    ] {
        assert_eq!(
            Model::new(&format!("acme,large,{version}")),
            bad,
            "{version}"
        );
    }
    for version in [
        "0",
        "2",
        "2.0",
        "2.1.3",
        "10.20.30",
        "18446744073709551615",
        "2.1-0",
    ] {
        assert!(
            Model::new(&format!("acme,large,{version}")).is_ok(),
            "{version}"
        );
    }
}

#[test]
fn a_model_is_bounded() {
    let long = format!("acme,large,1.{}", "1".repeat(MAX_MODEL_LEN));
    assert_eq!(
        Model::new(&long),
        Err(error(AgentPart::Model, AgentProblem::TooLong))
    );
    let fits = format!("acme,{},1", "l".repeat(MAX_MODEL_LEN - 7));
    assert_eq!(fits.len(), MAX_MODEL_LEN);
    assert!(Model::new(&fits).is_ok());
}

#[test]
fn errors_say_which_part_is_missing_or_wrong() {
    let text = |given: &str| Model::new(given).unwrap_err().to_string();
    assert!(text("acme").contains("family"), "{}", text("acme"));
    assert!(text("acme").contains("provider,family,version"));
    assert!(text("acme,large").contains("version"));
    assert!(text(",large,1").contains("provider"));
    assert!(text("Acme,large,1").contains("provider"));
    assert!(text("Acme,large,1").contains("'A'"));
    assert!(text("acme,large,v1").contains("version"));
    assert!(text("a,b,c,d").contains("three parts"));
    assert!(AgentId::new("").unwrap_err().to_string().contains("id"));
    assert!(
        AgentProgram::new("")
            .unwrap_err()
            .to_string()
            .contains("program")
    );
}

#[test]
fn versions_compare_by_their_numbers_within_one_family() {
    let compare = |a: &str, b: &str| model(a).compare_version(&model(b));
    assert_eq!(
        compare("acme,large,5.10", "acme,large,5.9"),
        Some(Ordering::Greater)
    );
    assert_eq!(
        compare("acme,large,5.9", "acme,large,5.10"),
        Some(Ordering::Less)
    );
    assert_eq!(
        compare("acme,large,2", "acme,large,10"),
        Some(Ordering::Less)
    );
    // What follows a `-` is not compared; a missing number is 0.
    assert_eq!(
        compare("acme,large,2.1-preview", "acme,large,2.1"),
        Some(Ordering::Equal)
    );
    assert_eq!(
        compare("acme,large,2", "acme,large,2.0.0"),
        Some(Ordering::Equal)
    );
    assert_eq!(
        compare("acme,large,2.0.1", "acme,large,2"),
        Some(Ordering::Greater)
    );
    // Another family, or another provider: no order.
    assert_eq!(compare("acme,small,9", "acme,large,1"), None);
    assert_eq!(compare("other,large,9", "acme,large,1"), None);
}

#[test]
fn a_pattern_with_a_plus_takes_the_version_and_later_of_its_family_alone() {
    let pattern = ModelPattern::new("acme,large,5.6+").unwrap();
    assert_eq!(pattern.to_string(), "acme,large,5.6+");
    assert_eq!(pattern.model(), &model("acme,large,5.6"));
    assert!(pattern.or_later());
    for taken in [
        "acme,large,5.6",
        "acme,large,5.6.0",
        "acme,large,5.6-preview",
        "acme,large,5.7",
        "acme,large,5.10",
        "acme,large,6",
    ] {
        assert!(pattern.matches(&model(taken)), "{taken}");
    }
    for left in [
        "acme,large,5.5",
        "acme,large,5",
        "acme,large,4.99",
        "acme,small,9",
        "other,large,9",
    ] {
        assert!(!pattern.matches(&model(left)), "{left}");
    }
}

#[test]
fn a_pattern_without_a_plus_takes_that_version_alone() {
    let pattern = ModelPattern::new("acme,large,5.6").unwrap();
    assert!(!pattern.or_later());
    assert_eq!(pattern.to_string(), "acme,large,5.6");
    assert!(pattern.matches(&model("acme,large,5.6")));
    assert!(pattern.matches(&model("acme,large,5.6-preview")));
    assert!(pattern.matches(&model("acme,large,5.6.0")));
    assert!(!pattern.matches(&model("acme,large,5.7")));
    assert!(!pattern.matches(&model("acme,large,5.5")));
}

#[test]
fn a_pattern_is_a_model_and_its_errors_are_the_models() {
    assert_eq!(
        ModelPattern::new("acme+"),
        Err(error(AgentPart::Family, AgentProblem::Missing))
    );
    assert_eq!(
        ModelPattern::new("acme,large,5.6++"),
        Err(error(AgentPart::Version, AgentProblem::Char('+')))
    );
    assert_eq!(
        ModelPattern::new("+"),
        Err(error(AgentPart::Model, AgentProblem::Empty))
    );
}

#[test]
fn an_id_and_a_program_are_bounded_texts_without_control_characters_or_spaces() {
    assert_eq!(AgentId::new("7f3a-01").unwrap().as_str(), "7f3a-01");
    assert_eq!(
        AgentProgram::new("acme-cli/3.1").unwrap().as_str(),
        "acme-cli/3.1"
    );
    for (bad, problem) in [
        (String::new(), AgentProblem::Empty),
        ("a b".to_owned(), AgentProblem::Char(' ')),
        ("a\tb".to_owned(), AgentProblem::Char('\t')),
        ("a\0b".to_owned(), AgentProblem::Char('\0')),
        ("a\u{7f}".to_owned(), AgentProblem::Char('\u{7f}')),
        ("x".repeat(MAX_AGENT_ID_LEN + 1), AgentProblem::TooLong),
    ] {
        assert_eq!(
            AgentId::new(&bad),
            Err(error(AgentPart::Id, problem)),
            "{bad:?}"
        );
    }
    assert!(AgentId::new(&"x".repeat(MAX_AGENT_ID_LEN)).is_ok());
    assert_eq!(
        AgentProgram::new(&"x".repeat(MAX_PROGRAM_LEN + 1)),
        Err(error(AgentPart::Program, AgentProblem::TooLong))
    );
    assert_eq!(
        AgentProgram::new("acme cli"),
        Err(error(AgentPart::Program, AgentProblem::Char(' ')))
    );
}

#[test]
fn an_agent_is_kept_in_the_fields_of_a_provenance() {
    let full = Agent {
        model: model("acme,large,2.1"),
        id: Some(AgentId::new("7f3a").unwrap()),
        program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
    };
    let provenance = full.provenance();
    assert_eq!(
        provenance,
        Provenance {
            agent: "acme-cli/3.1".to_owned(),
            model: Some("acme,large,2.1".to_owned()),
            session: Some("7f3a".to_owned()),
            on_behalf_of: None,
            transcript: None,
            extra: std::collections::BTreeMap::new(),
        }
    );
    assert_eq!(Agent::from_provenance(&provenance), Ok(Some(full)));

    // The model alone: the program is the fixed `unknown`, and there is no session.
    let bare = Agent {
        model: model("acme,large,2.1"),
        id: None,
        program: None,
    };
    let provenance = bare.provenance();
    assert_eq!(provenance.agent, UNKNOWN_PROGRAM);
    assert_eq!(provenance.session, None);
    assert_eq!(Agent::from_provenance(&provenance), Ok(Some(bare)));
}

#[test]
fn a_provenance_without_a_model_names_no_agent_and_a_bad_one_is_refused() {
    let mut provenance = Provenance {
        agent: "some tool".to_owned(),
        model: None,
        session: None,
        on_behalf_of: None,
        transcript: None,
        extra: std::collections::BTreeMap::new(),
    };
    assert_eq!(Agent::from_provenance(&provenance), Ok(None));
    provenance.model = Some("acme,large".to_owned());
    assert_eq!(
        Agent::from_provenance(&provenance),
        Err(error(AgentPart::Version, AgentProblem::Missing))
    );
    provenance.model = Some("acme,large,2".to_owned());
    assert_eq!(
        Agent::from_provenance(&provenance),
        Err(error(AgentPart::Program, AgentProblem::Char(' ')))
    );
    provenance.agent = "tool/1".to_owned();
    provenance.session = Some(String::new());
    assert_eq!(
        Agent::from_provenance(&provenance),
        Err(error(AgentPart::Id, AgentProblem::Empty))
    );
}

/// A part of a model: one to eight of its characters.
fn part() -> impl Strategy<Value = String> {
    "[a-z0-9._-]{1,8}"
}

proptest! {
    #[test]
    fn a_model_reads_back_as_written(
        provider in part(),
        family in part(),
        numbers in proptest::collection::vec(0u64..1000, 1..4),
        suffix in proptest::option::of("[a-z0-9._-]{1,6}"),
    ) {
        let mut version = numbers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if let Some(suffix) = &suffix {
            version.push('-');
            version.push_str(suffix);
        }
        let text = format!("{provider},{family},{version}");
        let found = Model::new(&text).unwrap();
        prop_assert_eq!(found.as_str(), text.as_str());
        prop_assert_eq!(found.numbers(), numbers.as_slice());
        prop_assert_eq!(found.suffix(), suffix.as_deref());
        let pattern = ModelPattern::new(&(text.clone() + "+")).unwrap();
        prop_assert!(pattern.matches(&found));
    }

    #[test]
    fn the_order_of_versions_is_the_order_of_their_numbers(
        a in proptest::collection::vec(0u64..20, 1..4),
        b in proptest::collection::vec(0u64..20, 1..4),
    ) {
        let text = |numbers: &[u64]| {
            let version: Vec<String> = numbers.iter().map(ToString::to_string).collect();
            format!("acme,large,{}", version.join("."))
        };
        let padded = |numbers: &[u64]| {
            let mut padded = numbers.to_vec();
            padded.resize(4, 0);
            padded
        };
        let expected = padded(&a).cmp(&padded(&b));
        prop_assert_eq!(model(&text(&a)).compare_version(&model(&text(&b))), Some(expected));
        let pattern = ModelPattern::new(&format!("{}+", text(&b))).unwrap();
        prop_assert_eq!(pattern.matches(&model(&text(&a))), expected != Ordering::Less);
    }

    #[test]
    fn any_text_parses_or_names_a_part(text in "\\PC{0,40}") {
        match Model::new(&text) {
            Ok(found) => prop_assert_eq!(found.as_str(), text.as_str()),
            Err(error) => prop_assert!(!error.to_string().is_empty()),
        }
    }
}
