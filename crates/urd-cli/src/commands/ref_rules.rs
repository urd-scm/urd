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
//!   who wrote the repository when they made them, among the approvers if given, and no
//!   file is merged on the server; `--no-approvals` turns it off. The kind, the paths or the
//!   approvers alone change those of the rule the ref has.
//! - `--self-refused`: the approvals of the changeset's own people (its author, its
//!   workspace's owner, its lander, and their agents) do not count; `--no-self-refused`,
//!   the default, counts them.
//! - `--approve-by [USER=]person|agent|either`... and `--approve-model [USER=]MODEL[+]`...:
//!   whose approvals count, for everyone or for one user, and the models an agent's must
//!   be of (`+` for that version or a later one of its provider and family). Given, they
//!   replace the entries of the rule; `--no-approve-by` removes them all. Models for a
//!   person's approvals alone are `usage`.
//! - `--approval-counting per-identity|per-person`: approvals count once per identity (the
//!   person, and each agent by its model and id), the default, or once per user.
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

use std::collections::BTreeMap;
use std::io;

use serde::Serialize;
use urd_engine::{
    Approvals, ApproveBy, Approver, AttestationKind, Counting, Error, Ref, RefName, RefRules,
    RefRulesRefusal, Refusal, RepoApi, Tested,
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
    /// Whether the approvals of the changeset's own people are refused.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub refuse_self: bool,
    /// Who may approve, for everyone (no user) and per user; anyone, of any model, if none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<ApproveByEntry>,
    /// How approvals count: `per-person`; absent for `per-identity`, the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counting: Option<&'static str>,
}

/// An entry of who may approve, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApproveByEntry {
    /// The user it is for; absent for everyone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Whose approvals count: `person`, `agent` or `either`.
    pub approver: &'static str,
    /// The models an agent's approval must be of, `+` for that version or a later one; any
    /// if none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

impl ApproveByEntry {
    /// The entry of `by`.
    fn of(by: &ApproveBy) -> Self {
        Self {
            user: by.user.clone(),
            approver: approver_word(by.approver),
            models: by.models.iter().map(ToString::to_string).collect(),
        }
    }

    /// The entry as a line for a person: who it is for, then whose approvals count, of
    /// which models.
    fn line(&self) -> String {
        let whose = match self.approver {
            "person" => "the person's alone",
            "agent" => "an agent's alone",
            _ => "the person's or an agent's",
        };
        let mut line = format!("{}: {whose}", self.user.as_deref().unwrap_or("anyone"));
        if !self.models.is_empty() {
            let models: Vec<String> = self
                .models
                .iter()
                .map(|model| match model.strip_suffix('+') {
                    Some(model) => format!("{model} or later"),
                    None => model.clone(),
                })
                .collect();
            line.push_str(", of ");
            line.push_str(&models.join(", or "));
        }
        line
    }

    /// The entry as a marker of `urd refs`: `approve-by:[USER=]WHO`.
    fn marker(&self) -> String {
        match &self.user {
            Some(user) => format!("approve-by:{user}={}", self.approver),
            None => format!("approve-by:{}", self.approver),
        }
    }
}

/// The word of `approver`.
fn approver_word(approver: Approver) -> &'static str {
    match approver {
        Approver::Person => "person",
        Approver::Agent => "agent",
        Approver::Either => "either",
    }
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
                refuse_self: approvals.refuse_self,
                by: approvals.by.iter().map(ApproveByEntry::of).collect(),
                counting: match approvals.counting {
                    Counting::PerPerson => Some("per-person"),
                    Counting::PerIdentity => None,
                },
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
    /// `tested:USER,...`, `approvals:N`, `approvers:USER,...`, `self-refused`,
    /// `approve-by:[USER=]WHO`..., `per-person`, `strict`, `squash`.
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
            if approvals.refuse_self {
                markers.push("self-refused".to_owned());
            }
            markers.extend(approvals.by.iter().map(ApproveByEntry::marker));
            if let Some(counting) = approvals.counting {
                markers.push(counting.to_owned());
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
            let other = if approvals.refuse_self {
                " other than its own people"
            } else {
                ""
            };
            writeln!(
                out,
                "  approvals  each changeset {paths} needs {} {} by writers{other}{among}, and \
                 no file is merged on the server",
                approvals.count, approvals.kind
            )?;
            for by in &approvals.by {
                writeln!(out, "  who        {}", by.line())?;
            }
            if approvals.counting.is_some() {
                writeln!(
                    out,
                    "  counted    once per person, whoever of them and their agents approved"
                )?;
            }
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
        || args.touches_who()
    {
        let mut approvals = match (rules.approvals.take(), args.approvals) {
            (Some(approvals), _) => approvals,
            (None, Some(count)) => Box::new(Approvals::new(count, AttestationKind::approval())),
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
        who(&mut approvals, args)?;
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

/// The rule of approvals `approvals` with the changes of `args` to who approves and how
/// approvals count.
///
/// # Errors
///
/// `usage` for models of a user whose entry takes the person's approvals alone, and for
/// two words of who approves for one user.
fn who(approvals: &mut Approvals, args: &RefRulesArgs) -> Result<(), Failure> {
    if args.self_refused || args.no_self_refused {
        approvals.refuse_self = args.self_refused;
    }
    if let Some(counting) = args.approval_counting {
        approvals.counting = counting;
    }
    if args.no_approve_by {
        approvals.by.clear();
    } else if !args.approve_by.is_empty() || !args.approve_model.is_empty() {
        let mut entries: BTreeMap<Option<String>, ApproveBy> = BTreeMap::new();
        let empty = |user: &Option<String>, approver| ApproveBy {
            user: user.clone(),
            approver,
            models: Vec::new(),
        };
        for (user, approver) in &args.approve_by {
            if entries
                .insert(user.clone(), empty(user, *approver))
                .is_some()
            {
                return Err(who_usage(
                    "--approve-by",
                    format!("--approve-by names {} twice", for_whom(user.as_deref())),
                ));
            }
        }
        for (user, model) in &args.approve_model {
            let found = entries
                .entry(user.clone())
                .or_insert_with(|| empty(user, Approver::Either));
            if found.approver == Approver::Person {
                return Err(who_usage(
                    "--approve-model",
                    format!(
                        "models for {}, whose approvals count as the person's alone",
                        for_whom(user.as_deref())
                    ),
                ));
            }
            found.models.push(model.clone());
        }
        approvals.by = entries.into_values().collect();
    }
    Ok(())
}

/// Who an entry of who approves is for, for a person.
fn for_whom(user: Option<&str>) -> String {
    user.map_or_else(|| "everyone".to_owned(), |user| format!("the user {user}"))
}

/// The `usage` failure of the option `argument` of who approves.
fn who_usage(argument: &str, message: String) -> Failure {
    Failure::new(
        message,
        Some(
            "give each user's word once, as `--approve-by bob=agent`, and models with agent \
             or either"
                .to_owned(),
        ),
        Details::Usage {
            problem: "invalid-value",
            argument: Some(argument.to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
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
        "the ref has no rule of approvals: --approval-kind, --approval-path, --approver and \
         the options of who approves change one",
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
            self_refused: false,
            no_self_refused: false,
            approve_by: Vec::new(),
            approve_model: Vec::new(),
            no_approve_by: false,
            approval_counting: None,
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
                approvers: vec!["bob".to_owned(), "cleo".to_owned()],
                ..Approvals::new(2, AttestationKind::approval())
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
