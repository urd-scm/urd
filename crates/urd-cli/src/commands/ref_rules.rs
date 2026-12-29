//! `urd ref rules REF [options]`: the rules a land onto a ref keeps, shown or set.
//!
//! With no option, the rules are shown. With options, each changes one rule of those the
//! ref has, the others left as they are, and the rules are set on the condition that the
//! ref is at the version read: where it moved meanwhile (a land, or another change of its
//! rules), it is read again and the options applied again, a few times at most.
//!
//! - `--tested [--ci-kind KIND] --ci-by USER...`: a land needs an attestation of the kind
//!   (`ci` if absent), holding, of the tree the ref would move to, by one of the users;
//!   `--no-tested` turns it off. A ref that has the rule keeps its users unless `--ci-by`
//!   names others; one that has not needs at least one (`usage` otherwise).
//! - `--approvals N [--approval-kind KIND] [--approval-path PATH]... [--approver USER]...`:
//!   each changeset of the stack that changes a path under one of the paths (any path if
//!   none) needs `N` attestations of the kind (`approval` if absent) of its change, by users
//!   who wrote the repository when they made them, other than its author, among the
//!   approvers if given, and no file is merged on the server; `--no-approvals` turns it off.
//!   The kind, the paths or the approvers alone change those of the rule the ref has.
//! - `--strict`: a file both the stack and the ref changed is refused, never merged;
//!   `--no-strict` turns it off.
//! - `--squash`: lands must be squashed; `--no-squash` turns it off.
//!
//! A ref with any of these rules moves only by a land, which checks them. On a server, the
//! rules are set with a token that administers the repository (`denied` otherwise); each
//! change is logged with who made it, when, and the rules before and after.
//!
//! The answer is the document `urd.ref-rules.v1`: the ref, its changeset, how it moves, its
//! rules (an absent rule is off), and what was done: `shown`, `set` or `unchanged`.

use std::io;

use serde::Serialize;
use urd_engine::{
    Approvals, AttestationKind, Error, Ref, RefName, RefRules, RefRulesRefusal, Refusal, RepoApi,
    Tested,
};
use urd_env::Env;

use crate::cli::RefRulesArgs;
use crate::commands::refs::moves_word;
use crate::commands::switch::no_such_reference;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, Access, engine_failure};
use crate::repository::Location;

/// How many times the rules are set again over a ref that moved meanwhile.
const TRIES: usize = 8;

/// The rules of lands of a ref, as a document writes them: an absent rule is off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RulesEntry {
    /// A land needs an attestation of the tree the ref would move to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested: Option<TestedEntry>,
    /// Each changeset that changes a covered path needs approvals.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<ApprovalsEntry>,
    /// A file both sides changed is refused, never merged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
    /// Lands must be squashed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub squash: bool,
}

/// A rule of a tested tree, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TestedEntry {
    /// The kind of attestation that counts.
    pub kind: String,
    /// The users whose attestations count.
    pub by: Vec<String>,
}

/// A rule of approvals, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApprovalsEntry {
    /// How many each changeset needs, by distinct users who write the repository, other
    /// than its author.
    pub count: u32,
    /// The kind of attestation that counts.
    pub kind: String,
    /// The paths whose changes need them; every path if none.
    pub paths: Vec<String>,
    /// The users whose approvals count; any user who writes the repository if none.
    pub approvers: Vec<String>,
}

impl RulesEntry {
    /// The entry of `rules`.
    pub fn of(rules: &RefRules) -> Self {
        Self {
            tested: rules.tested.as_ref().map(|tested| TestedEntry {
                kind: tested.kind.to_string(),
                by: tested.by.clone(),
            }),
            approvals: rules.approvals.as_ref().map(|approvals| ApprovalsEntry {
                count: approvals.count,
                kind: approvals.kind.to_string(),
                paths: approvals
                    .paths
                    .iter()
                    .map(|path| path.as_str().to_owned())
                    .collect(),
                approvers: approvals.approvers.clone(),
            }),
            strict: rules.strict,
            squash: rules.squash,
        }
    }

    /// Whether no rule is on.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The short markers of the rules that are on, as `urd refs` writes them:
    /// `tested:USER,...`, `approvals:N`, `approvers:USER,...`, `strict`, `squash`.
    pub fn markers(&self) -> Vec<String> {
        let mut markers = Vec::new();
        if let Some(tested) = &self.tested {
            markers.push(format!("tested:{}", tested.by.join(",")));
        }
        if let Some(approvals) = &self.approvals {
            markers.push(format!("approvals:{}", approvals.count));
            if !approvals.approvers.is_empty() {
                markers.push(format!("approvers:{}", approvals.approvers.join(",")));
            }
        }
        if self.strict {
            markers.push("strict".to_owned());
        }
        if self.squash {
            markers.push("squash".to_owned());
        }
        markers
    }
}

/// The answer of `urd ref rules`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefRulesAnswer {
    /// The ref.
    pub reference: String,
    /// The changeset it is at.
    pub changeset: String,
    /// How it moves: `forward` or `anywhere`.
    pub moves: &'static str,
    /// Its rules of lands.
    pub rules: RulesEntry,
    /// What was done: `shown`, `set`, or `unchanged` (the rules were as asked).
    pub action: &'static str,
}

impl Document for RefRulesAnswer {
    const SCHEMA: &'static str = "urd.ref-rules.v1";
}

impl Answer for RefRulesAnswer {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let changeset: String = self
            .changeset
            .chars()
            .take(crate::commands::commit::SHORT_ID_DIGITS)
            .collect();
        let done = match self.action {
            "set" => ": rules set",
            "unchanged" => ": rules as asked already",
            _ => "",
        };
        writeln!(
            out,
            "{} at {changeset}, moves {}{done}",
            self.reference, self.moves
        )?;
        let rules = &self.rules;
        if rules.is_empty() {
            return writeln!(out, "  no rules of lands: any land that settles lands");
        }
        if let Some(tested) = &rules.tested {
            writeln!(
                out,
                "  tested     the tree it moves to needs an attestation {} by {}",
                tested.kind,
                tested.by.join(" or ")
            )?;
        }
        if let Some(approvals) = &rules.approvals {
            let paths = if approvals.paths.is_empty() {
                "of any path".to_owned()
            } else {
                format!("under {}", approvals.paths.join(", "))
            };
            let among = if approvals.approvers.is_empty() {
                String::new()
            } else {
                format!(" among {}", approvals.approvers.join(", "))
            };
            writeln!(
                out,
                "  approvals  each changeset {paths} needs {} {} by writers other than its \
                 author{among}, and no file is merged on the server",
                approvals.count, approvals.kind
            )?;
        }
        if rules.strict {
            writeln!(
                out,
                "  strict     a file both sides changed is refused, never merged"
            )?;
        }
        if rules.squash {
            writeln!(out, "  squash     lands must be squashed")?;
        }
        writeln!(out, "  it moves only by `urd land`, which checks them")
    }
}

/// Runs `urd ref rules`: shows the rules of the ref, or sets them as `args` say.
///
/// # Errors
///
/// `no-such-reference`; `usage` for a kind, paths or approvers given to a ref without a
/// rule of approvals and without `--approvals`, and for `--tested` without `--ci-by` on a
/// ref that has no rule of a tested tree; `rejected` for rules the repository
/// refuses or does not keep; `denied` on a server, with a token that does not administer
/// the repository; `changed-during-call` for a ref that kept moving; the failures of the
/// repository.
pub async fn run<E: Env>(
    args: &RefRulesArgs,
    context: &mut Context<E>,
) -> Result<RefRulesAnswer, Failure> {
    let location = context.repository().await?;
    let access = if args.changes() {
        Access::Writing
    } else {
        Access::Reading
    };
    let opened = repo::open_api(context, &location, access).await?;
    let answer = rules(&opened.engine, &location, args).await;
    opened.close(context).await;
    answer
}

/// Shows or sets the rules of the ref `args` names, through `api`.
///
/// # Errors
///
/// As [`run`].
pub async fn rules<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &RefRulesArgs,
) -> Result<RefRulesAnswer, Failure> {
    let name = &args.reference;
    let failed = |error: &Error| rules_failure(error, name, location);
    let mut now = read(api, name, location).await?;
    if !args.changes() {
        return Ok(answer(name, &now, "shown"));
    }
    for _ in 0..TRIES {
        let rules = changed(&now.rules, args)?;
        if rules == now.rules {
            return Ok(answer(name, &now, "unchanged"));
        }
        match api.set_ref_rules(name, rules, now.version).await {
            Ok(set) => return Ok(answer(name, &set, "set")),
            Err(Error::RefMoved { now: Some(moved) }) => now = moved,
            Err(Error::RefMoved { now: None }) => return Err(no_such_reference(name)),
            Err(error) => return Err(failed(&error)),
        }
    }
    Err(engine_failure(
        &Error::Refused(Refusal::ChangedDuringCall),
        location,
    ))
}

/// The ref `name`, read through `api`.
async fn read<A: RepoApi>(api: &A, name: &RefName, location: &Location) -> Result<Ref, Failure> {
    api.reference(name)
        .await
        .map_err(|error| engine_failure(&error, location))?
        .ok_or_else(|| no_such_reference(name))
}

/// The answer for the ref `name`, as it is at `now`, after `action`.
fn answer(name: &RefName, now: &Ref, action: &'static str) -> RefRulesAnswer {
    RefRulesAnswer {
        reference: name.to_string(),
        changeset: now.head.to_string(),
        moves: moves_word(now.rules.moves),
        rules: RulesEntry::of(&now.rules),
        action,
    }
}

/// The rules `rules` with the changes of `args`.
///
/// # Errors
///
/// `usage` for a kind, paths or approvers where the ref has no rule of approvals and the
/// line gives no count, and for a rule of a tested tree that would name no user.
fn changed(rules: &RefRules, args: &RefRulesArgs) -> Result<RefRules, Failure> {
    let mut rules = rules.clone();
    if args.no_tested {
        rules.tested = None;
    } else if args.tested || args.ci_kind.is_some() || !args.ci_by.is_empty() {
        let mut tested = rules.tested.take().unwrap_or_else(|| {
            Box::new(Tested {
                kind: AttestationKind::ci(),
                by: Vec::new(),
            })
        });
        if let Some(kind) = &args.ci_kind {
            tested.kind = kind.clone();
        }
        if !args.ci_by.is_empty() {
            tested.by.clone_from(&args.ci_by);
        }
        if tested.by.is_empty() {
            return Err(no_testers());
        }
        rules.tested = Some(tested);
    }
    if args.no_approvals {
        rules.approvals = None;
    } else if args.approvals.is_some()
        || args.approval_kind.is_some()
        || !args.approval_path.is_empty()
        || !args.approver.is_empty()
    {
        let mut approvals = match (rules.approvals.take(), args.approvals) {
            (Some(approvals), _) => approvals,
            (None, Some(count)) => Box::new(Approvals {
                count,
                kind: AttestationKind::approval(),
                paths: Vec::new(),
                approvers: Vec::new(),
            }),
            (None, None) => return Err(no_count()),
        };
        if let Some(count) = args.approvals {
            approvals.count = count;
        }
        if let Some(kind) = &args.approval_kind {
            approvals.kind = kind.clone();
        }
        if !args.approval_path.is_empty() {
            approvals.paths.clone_from(&args.approval_path);
        }
        if !args.approver.is_empty() {
            approvals.approvers.clone_from(&args.approver);
        }
        rules.approvals = Some(approvals);
    }
    if args.strict || args.no_strict {
        rules.strict = args.strict;
    }
    if args.squash || args.no_squash {
        rules.squash = args.squash;
    }
    Ok(rules)
}

/// The failure of a rule of a tested tree that names no user whose attestations count.
fn no_testers() -> Failure {
    Failure::new(
        "a tested ref names the users whose attestations of a tree count, and none is named",
        Some("name CI's user, as `--ci-by ci-bot`".to_owned()),
        Details::Usage {
            problem: "missing-argument",
            argument: Some("--ci-by".to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
}

/// The failure of a kind, paths or approvers given without a count to a ref that has no
/// rule of approvals.
fn no_count() -> Failure {
    Failure::new(
        "the ref has no rule of approvals: --approval-kind, --approval-path and --approver \
         change one",
        Some("give the count too, as `--approvals 1`".to_owned()),
        Details::Usage {
            problem: "missing-argument",
            argument: Some("--approvals".to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
}

/// The failure of a change of the rules of the ref `name` that failed with `error`.
fn rules_failure(error: &Error, name: &RefName, location: &Location) -> Failure {
    match error {
        Error::Refused(Refusal::RefRules(RefRulesRefusal::NotKept)) => Failure::new(
            format!("the repository keeps no rules of lands for `{name}`"),
            Some("the server is of an earlier version: update it first".to_owned()),
            Details::Rejected {
                reason: "rules-not-kept",
                changeset: None,
                path: None,
            },
        ),
        _ => engine_failure(error, location),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(name: &str) -> RefRulesArgs {
        RefRulesArgs {
            reference: RefName::new(name).unwrap(),
            tested: false,
            ci_kind: None,
            ci_by: Vec::new(),
            no_tested: false,
            approvals: None,
            approval_kind: None,
            approval_path: Vec::new(),
            approver: Vec::new(),
            no_approvals: false,
            strict: false,
            no_strict: false,
            squash: false,
            no_squash: false,
        }
    }

    #[test]
    fn options_change_their_rule_and_leave_the_others() {
        let none = RefRules::default();
        let mut line = args("main");
        assert!(!line.changes());
        line.tested = true;
        line.approvals = Some(2);
        line.squash = true;
        // A tested tree with no user to attest it: say who.
        assert!(changed(&none, &line).is_err());
        line.ci_by = vec!["ci-bot".to_owned()];
        let set = changed(&none, &line).unwrap();
        let tested = set.tested.as_ref().unwrap();
        assert_eq!(tested.kind, AttestationKind::ci());
        assert_eq!(tested.by, ["ci-bot"]);
        assert_eq!(set.approvals.as_ref().unwrap().count, 2);
        assert_eq!(
            set.approvals.as_ref().unwrap().kind,
            AttestationKind::approval()
        );
        assert!(set.squash && !set.strict);
        // `--tested` again keeps the kind and the users set; the paths alone change those of
        // the rule, the approvers alone theirs.
        let mut again = args("main");
        again.tested = true;
        again.approval_path = vec![urd_types::path::RepoPath::new("src").unwrap()];
        again.approver = vec!["bob".to_owned()];
        let kind = AttestationKind::new("ci/linux").unwrap();
        let with_kind = RefRules {
            tested: Some(Box::new(Tested {
                kind: kind.clone(),
                by: vec!["ci-mac".to_owned()],
            })),
            ..set.clone()
        };
        let next = changed(&with_kind, &again).unwrap();
        assert_eq!(next.tested, with_kind.tested);
        assert_eq!(next.approvals.as_ref().unwrap().count, 2);
        assert_eq!(next.approvals.as_ref().unwrap().paths.len(), 1);
        assert_eq!(next.approvals.as_ref().unwrap().approvers, ["bob"]);
        assert!(next.squash);
        // `--ci-by` alone turns the rule on, or replaces its users.
        let mut by = args("main");
        by.ci_by = vec!["ci-a".to_owned(), "ci-b".to_owned()];
        assert_eq!(
            changed(&next, &by).unwrap().tested.unwrap().by,
            ["ci-a", "ci-b"]
        );
        assert_eq!(
            changed(&none, &by).unwrap().tested.unwrap().kind,
            AttestationKind::ci()
        );
        // Off.
        let mut off = args("main");
        off.no_tested = true;
        off.no_approvals = true;
        off.no_squash = true;
        assert_eq!(changed(&next, &off).unwrap(), RefRules::default());
        // A kind of approvals, or approvers, without a rule of them: say the count.
        let mut kind_only = args("main");
        kind_only.approval_kind = Some(AttestationKind::new("review").unwrap());
        assert!(changed(&none, &kind_only).is_err());
        let mut approvers_only = args("main");
        approvers_only.approver = vec!["bob".to_owned()];
        assert!(changed(&none, &approvers_only).is_err());
    }

    #[test]
    fn markers_name_the_rules_that_are_on() {
        assert_eq!(
            RulesEntry::of(&RefRules::default()).markers(),
            Vec::<String>::new()
        );
        let rules = RefRules {
            tested: Some(Box::new(Tested {
                kind: AttestationKind::ci(),
                by: vec!["ci-bot".to_owned(), "ci-mac".to_owned()],
            })),
            approvals: Some(Box::new(Approvals {
                count: 2,
                kind: AttestationKind::approval(),
                paths: Vec::new(),
                approvers: vec!["bob".to_owned(), "cleo".to_owned()],
            })),
            strict: true,
            squash: true,
            ..RefRules::default()
        };
        assert_eq!(
            RulesEntry::of(&rules).markers(),
            [
                "tested:ci-bot,ci-mac",
                "approvals:2",
                "approvers:bob,cleo",
                "strict",
                "squash"
            ]
        );
    }
}
