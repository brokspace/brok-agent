//! Deterministic routing: which configured provider serves a request.
//!
//! The same inputs and settings always give the same decision, and every
//! decision carries its reasons. Nothing here calls a model, and nothing keeps
//! prompt or source text: a [`Task`] holds counts and flags only. Hard
//! constraints (the provider exists, the privacy rule of the role) come
//! before any preference, and an optional recommendation from a local decision
//! model (brokspace/brok-agent#91, #92) is only one input, never the authority.

use std::fmt;

use serde::Deserialize;

use crate::settings::{LlmConfig, LlmProvider, OrchestrationSettings};

/// A job a model can be given in a workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Answers the question.
    Primary,
    /// Breaks the work down.
    Planner,
    /// Checks an answer.
    Reviewer,
    /// Merges several answers.
    Synthesizer,
}

impl Role {
    /// The key of `llm.roles`.
    pub fn name(self) -> &'static str {
        match self {
            Role::Primary => "primary",
            Role::Planner => "planner",
            Role::Reviewer => "reviewer",
            Role::Synthesizer => "synthesizer",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What is known about a request: counts and flags, never its text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Task {
    /// The request runs under a skill.
    pub skill: bool,
    /// Characters of the question.
    pub question_chars: usize,
}

/// What the person asked for explicitly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Explicit<'a> {
    /// A provider by name (`--provider`).
    pub provider: Option<&'a str>,
    /// A role by name.
    pub role: Option<Role>,
}

/// A suggestion of a local decision model: a role and how sure it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Recommendation {
    /// The suggested role.
    pub role: Role,
    /// From 0 to 1.
    pub confidence: f32,
}

/// Confidence below which a recommendation is ignored.
pub const MIN_CONFIDENCE: f32 = 0.6;

/// Where a decision came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The person named a provider or a role.
    Explicit,
    /// A configured rule matched the task.
    Rule,
    /// A local decision model recommended it.
    DecisionModel,
    /// No orchestration choice applied: `llm.default`, as before.
    Default,
}

/// The provider chosen and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision<'a> {
    /// Key in `llm.providers`.
    pub provider: &'a str,
    /// The provider's model.
    pub model: &'a str,
    /// The role served, when a role was involved.
    pub role: Option<Role>,
    /// What decided.
    pub source: Source,
    /// Short sentences: what matched, what was skipped and why.
    pub reasons: Vec<String>,
}

/// Why nothing could be chosen.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoutingError {
    /// The configuration has no provider the request may use.
    #[error("{0}")]
    NoEligibleProvider(String),
}

/// Chooses the provider for a request.
///
/// Order: an explicit provider, an explicit role, the first matching rule, a
/// confident recommendation, then the legacy default. A provider that breaks a
/// hard constraint is never chosen: an explicit one is an error, the others are
/// skipped with a reason.
pub fn route<'a>(
    llm: &'a LlmConfig,
    settings: &OrchestrationSettings,
    task: Task,
    explicit: Explicit<'_>,
    recommendation: Option<Recommendation>,
) -> Result<Decision<'a>, RoutingError> {
    let mut reasons = Vec::new();

    if let Some(name) = explicit.provider {
        let (name, provider) = llm.resolve(Some(name)).map_err(|e| RoutingError::NoEligibleProvider(e.to_string()))?;
        return Ok(decision(
            name,
            provider,
            None,
            Source::Explicit,
            vec![format!("the provider `{name}` was asked for")],
        ));
    }

    if let Some(role) = explicit.role {
        let picked = serve(llm, settings, role, &mut reasons)
            .ok_or_else(|| RoutingError::NoEligibleProvider(reasons.join("; ")))?;
        reasons.push(format!("the role `{role}` was asked for"));
        return Ok(decision(picked.0, picked.1, Some(role), Source::Explicit, reasons));
    }

    for rule in settings.rules.iter().filter(|rule| rule.matches(task)) {
        if let Some(picked) = serve(llm, settings, rule.role, &mut reasons) {
            reasons.push(format!("a rule sends this kind of task to `{}`", rule.role));
            return Ok(decision(picked.0, picked.1, Some(rule.role), Source::Rule, reasons));
        }
    }

    if let Some(recommended) = recommendation {
        if recommended.confidence < MIN_CONFIDENCE {
            reasons.push(format!(
                "the decision model's recommendation ({:.2}) is below {MIN_CONFIDENCE:.2}: ignored",
                recommended.confidence
            ));
        } else if let Some(picked) = serve(llm, settings, recommended.role, &mut reasons) {
            reasons
                .push(format!("the decision model recommended `{}` ({:.2})", recommended.role, recommended.confidence));
            return Ok(decision(picked.0, picked.1, Some(recommended.role), Source::DecisionModel, reasons));
        }
    }

    let (name, provider) = llm.resolve(None).map_err(|e| RoutingError::NoEligibleProvider(e.to_string()))?;
    reasons.push(format!("`llm.default` (`{name}`)"));
    Ok(decision(name, provider, None, Source::Default, reasons))
}

fn decision<'a>(
    provider: &'a str,
    entry: &'a LlmProvider,
    role: Option<Role>,
    source: Source,
    reasons: Vec<String>,
) -> Decision<'a> {
    Decision { provider, model: &entry.model, role, source, reasons }
}

/// The provider that serves `role`, if one is eligible; says why not otherwise.
fn serve<'a>(
    llm: &'a LlmConfig,
    settings: &OrchestrationSettings,
    role: Role,
    reasons: &mut Vec<String>,
) -> Option<(&'a str, &'a LlmProvider)> {
    // A role that is not set is served by the default provider.
    let name = llm.roles.get(role.name()).map_or(llm.default.as_str(), String::as_str);
    let Some((key, provider)) = llm.providers.get_key_value(name) else {
        reasons.push(format!("the role `{role}` names `{name}`, which is not a configured provider: skipped"));
        return None;
    };
    if settings.local_only_roles.contains(&role) && !provider.runs_here() {
        reasons.push(format!("the role `{role}` is local only and `{key}` is not on this machine: skipped"));
        return None;
    }
    Some((key.as_str(), provider))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::settings::Rule;

    fn provider(url: &str, model: &str) -> LlmProvider {
        LlmProvider {
            base_url: url.into(),
            model: model.into(),
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            max_input_tokens: None,
            ..Default::default()
        }
    }

    fn llm(roles: &[(&str, &str)]) -> LlmConfig {
        LlmConfig {
            default: "local".into(),
            providers: BTreeMap::from([
                ("local".into(), provider("http://localhost:11434/v1", "small")),
                ("hosted".into(), provider("https://llm.example.com/v1", "big")),
            ]),
            fallback: Vec::new(),
            fallback_chain: Vec::new(),
            roles: roles.iter().map(|(r, p)| ((*r).to_owned(), (*p).to_owned())).collect(),
        }
    }

    fn on() -> OrchestrationSettings {
        OrchestrationSettings { enabled: true, ..OrchestrationSettings::default() }
    }

    fn pick(
        llm: &LlmConfig,
        settings: &OrchestrationSettings,
        explicit: Explicit<'_>,
        recommendation: Option<Recommendation>,
    ) -> Result<(String, Source), RoutingError> {
        route(llm, settings, Task::default(), explicit, recommendation).map(|d| (d.provider.to_owned(), d.source))
    }

    #[test]
    fn nothing_asked_for_is_the_legacy_default() {
        let llm = llm(&[]);
        let d = route(&llm, &on(), Task::default(), Explicit::default(), None).unwrap();
        assert_eq!((d.provider, d.model, d.source, d.role), ("local", "small", Source::Default, None));
        assert!(d.reasons[0].contains("llm.default"));
    }

    #[test]
    fn a_role_resolves_to_its_provider_and_unset_roles_use_the_default() {
        let llm = llm(&[("reviewer", "hosted")]);
        let asked = |role| pick(&llm, &on(), Explicit { role: Some(role), provider: None }, None).unwrap();
        assert_eq!(asked(Role::Reviewer), ("hosted".into(), Source::Explicit));
        assert_eq!(asked(Role::Planner), ("local".into(), Source::Explicit));
        let d =
            route(&llm, &on(), Task::default(), Explicit { role: Some(Role::Reviewer), provider: None }, None).unwrap();
        assert_eq!((d.model, d.role), ("big", Some(Role::Reviewer)));
    }

    #[test]
    fn an_explicit_provider_wins_over_everything_and_must_exist() {
        let llm = llm(&[("primary", "hosted")]);
        let mut settings = on();
        settings.rules = vec![Rule { skill: None, min_chars: None, role: Role::Primary }];
        let explicit = Explicit { provider: Some("local"), role: Some(Role::Primary) };
        assert_eq!(pick(&llm, &settings, explicit, None).unwrap(), ("local".into(), Source::Explicit));
        let unknown = pick(&llm, &settings, Explicit { provider: Some("nope"), role: None }, None).unwrap_err();
        assert!(unknown.to_string().contains("nope"), "{unknown}");
    }

    #[test]
    fn a_rule_picks_the_role_for_the_kind_of_task() {
        let llm = llm(&[("reviewer", "hosted")]);
        let mut settings = on();
        settings.rules = vec![
            Rule { skill: Some(true), min_chars: None, role: Role::Reviewer },
            Rule { skill: None, min_chars: Some(2000), role: Role::Primary },
        ];
        let d = route(&llm, &settings, Task { skill: true, question_chars: 10 }, Explicit::default(), None).unwrap();
        assert_eq!((d.provider, d.source, d.role), ("hosted", Source::Rule, Some(Role::Reviewer)));
        let long =
            route(&llm, &settings, Task { skill: false, question_chars: 3000 }, Explicit::default(), None).unwrap();
        assert_eq!((long.provider, long.role), ("local", Some(Role::Primary)));
        let short =
            route(&llm, &settings, Task { skill: false, question_chars: 5 }, Explicit::default(), None).unwrap();
        assert_eq!(short.source, Source::Default);
    }

    #[test]
    fn a_local_only_role_never_goes_to_a_hosted_provider() {
        let llm = llm(&[("reviewer", "hosted")]);
        let mut settings = on();
        settings.local_only_roles = vec![Role::Reviewer];
        let asked = Explicit { role: Some(Role::Reviewer), provider: None };
        let error = pick(&llm, &settings, asked, None).unwrap_err().to_string();
        assert!(error.contains("local only") && error.contains("hosted"), "{error}");

        // A rule or a recommendation that would break it is skipped, and the default answers.
        settings.rules = vec![Rule { skill: None, min_chars: None, role: Role::Reviewer }];
        let recommended = Recommendation { role: Role::Reviewer, confidence: 0.99 };
        let d = route(&llm, &settings, Task::default(), Explicit::default(), Some(recommended)).unwrap();
        assert_eq!((d.provider, d.source), ("local", Source::Default));
        assert!(d.reasons.iter().any(|r| r.contains("local only")), "{:?}", d.reasons);
    }

    #[test]
    fn a_recommendation_is_one_input_and_never_beats_a_rule_or_low_confidence() {
        let llm = llm(&[("reviewer", "hosted"), ("planner", "local")]);
        let recommended = |role, confidence| Some(Recommendation { role, confidence });
        let sure = route(&llm, &on(), Task::default(), Explicit::default(), recommended(Role::Reviewer, 0.9)).unwrap();
        assert_eq!((sure.provider, sure.source), ("hosted", Source::DecisionModel));
        let unsure =
            route(&llm, &on(), Task::default(), Explicit::default(), recommended(Role::Reviewer, 0.3)).unwrap();
        assert_eq!((unsure.provider, unsure.source), ("local", Source::Default));
        assert!(unsure.reasons.iter().any(|r| r.contains("ignored")));

        let mut settings = on();
        settings.rules = vec![Rule { skill: None, min_chars: None, role: Role::Planner }];
        let ruled =
            route(&llm, &settings, Task::default(), Explicit::default(), recommended(Role::Reviewer, 0.99)).unwrap();
        assert_eq!((ruled.provider, ruled.source), ("local", Source::Rule));
    }

    #[test]
    fn a_role_naming_a_missing_provider_is_never_selected() {
        let llm = llm(&[("reviewer", "gone")]);
        let error = pick(&llm, &on(), Explicit { role: Some(Role::Reviewer), provider: None }, None).unwrap_err();
        assert!(error.to_string().contains("not a configured provider"), "{error}");
        let none = LlmConfig {
            default: String::new(),
            providers: BTreeMap::new(),
            fallback: Vec::new(),
            fallback_chain: Vec::new(),
            roles: BTreeMap::new(),
        };
        assert!(route(&none, &on(), Task::default(), Explicit::default(), None).is_err());
    }

    #[test]
    fn identical_inputs_give_identical_decisions() {
        let llm = llm(&[("reviewer", "hosted")]);
        let task = Task { skill: true, question_chars: 40 };
        let settings = OrchestrationSettings {
            rules: vec![Rule { skill: Some(true), min_chars: None, role: Role::Reviewer }],
            ..on()
        };
        let first = route(&llm, &settings, task, Explicit::default(), None).unwrap();
        for _ in 0..5 {
            assert_eq!(route(&llm, &settings, task, Explicit::default(), None).unwrap(), first);
        }
    }
}
