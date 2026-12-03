//! Cedar for AgentStateGraph policies, evaluated in-process (DESIGN.md
//! Plan F t-004).
//!
//! [`CedarEvaluator`] is an [`ExternalEvaluator`]: register it with a
//! [`PolicyStore`](agentstategraph_policy::PolicyStore), and a policy whose
//! `external_evaluator` is `cedar` is decided by its Cedar source. Policies
//! are parsed once and kept, keyed by their text, and evaluated with the
//! [`cedar_policy`] crate: no process, no `cedar` binary.
//!
//! # What a Cedar policy sees
//!
//! - **principal**: `Agent::"<agent id>"`, the agent making the call. With a
//!   caller ([`ExternalEvaluator::evaluate_as`], as the
//!   [`PolicyAuthorizer`](agentstategraph_policy::PolicyAuthorizer) asks):
//!   - its attributes are the context's attributes, plus `device` when the
//!     context has one;
//!   - it is in `Principal::"<principal id>"`, who authorized the call,
//!     and that is in a `Group::"<name>"` for each of the context's groups.
//!
//!   So `principal in Group::"team-a"` and `principal in
//!   Principal::"human/alice"` both work. With an agent id alone
//!   ([`ExternalEvaluator::evaluate`]), it has no attributes or parents.
//! - **action**: `Action::"<action>"`. For the authorizer, the scoped
//!   operation's action name: `read`, `write`, `merge`, `admin`,
//!   `read_across` and so on.
//! - **resource**: `Situation::"default"`.
//! - **context**: `{ "situation": { ... } }`, the situation's keys. For the
//!   authorizer: `namespace`, and `ref`, `path` and `id` when the operation
//!   names them. Test for the optional ones with `has`.
//!
//! ```cedar
//! permit(principal in Group::"team-a", action, resource)
//!     when { context.situation.namespace == "team-a" };
//! forbid(principal, action == Action::"admin", resource)
//!     unless { principal in Group::"admins" };
//! ```
//!
//! Attribute values are JSON: strings, integers, booleans, lists (sets) and
//! objects (records). Cedar has no floating-point numbers, so a context with
//! a float attribute fails to evaluate.
//!
//! # Decisions
//!
//! - Allowed: [`Decision::Allow`], naming the first policy that permitted it
//!   (its `@id` annotation, else Cedar's id such as `policy0`).
//! - Forbidden by a `forbid` policy: [`Decision::Deny`], naming it.
//! - No `permit` applies: [`Decision::NoPolicyMatch`], so the Cedar policy
//!   has no say, and other policies decide. (The `cedar` CLI runner this
//!   replaces mapped this to a deny.)
//! - A `forbid` policy that errors (an attribute it reads is missing, say)
//!   fails the evaluation: skipped, it couldn't forbid, and the call could
//!   be allowed. A `permit` that errors is skipped, as Cedar skips it, since
//!   skipping it can only allow less.
//!
//! # Sources
//!
//! - [`EvaluatorSource::Inline`]: the body is Cedar source.
//! - [`EvaluatorSource::FilePath`]: the file is read at each evaluation and
//!   parsed when its text changes.
//! - [`EvaluatorSource::CommitRef`]: not supported; returns
//!   [`ExternalError::SourceResolution`].
//!
//! The `cedar` CLI runner is still here, deprecated, as
//! [`CedarEvaluator::new_with_path`].

use std::collections::HashMap;
use std::io::ErrorKind;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentstategraph::CallContext;
use agentstategraph_policy::external::{
    DEFAULT_TIMEOUT, ExternalError, ExternalEvaluator, ExternalEvaluatorRegistry, wait_with_timeout,
};
use agentstategraph_policy::selector::Situation;
use agentstategraph_policy::types::{Decision, EvaluatorSource};
use cedar_policy::{
    AuthorizationError, Authorizer, Context, Effect, Entities, EntityId, EntityTypeName, EntityUid,
    PolicySet, Request,
};

/// How many parsed policy sets are kept. Past this, they're all dropped
/// and parsed again as they're used.
const KEPT_POLICY_SETS: usize = 256;

/// A registry with in-process Cedar ([`CedarEvaluator::new`]) registered,
/// for [`PolicyStore::with_external_evaluators`] or a binding's
/// [`Guarded::from_json`].
///
/// [`PolicyStore::with_external_evaluators`]: agentstategraph_policy::PolicyStore::with_external_evaluators
/// [`Guarded::from_json`]: agentstategraph_policy::Guarded::from_json
pub fn registry() -> Arc<ExternalEvaluatorRegistry> {
    let mut registry = ExternalEvaluatorRegistry::new();
    registry.register(Arc::new(CedarEvaluator::new()));
    Arc::new(registry)
}

/// Evaluates Cedar policies. See the [crate docs](crate).
pub struct CedarEvaluator {
    engine: Engine,
    /// Parsed policy sets, by their source text.
    parsed: Mutex<HashMap<String, Arc<PolicySet>>>,
}

enum Engine {
    InProcess,
    /// The deprecated `cedar authorize` runner.
    Cli {
        path: String,
        timeout: Duration,
    },
}

impl CedarEvaluator {
    /// Evaluate in-process.
    pub fn new() -> Self {
        Self {
            engine: Engine::InProcess,
            parsed: Mutex::new(HashMap::new()),
        }
    }

    /// Shell out to the `cedar` binary at `cedar_path` for each
    /// evaluation, as this runner did before it evaluated in-process. Its
    /// requests have no caller attributes or groups, and it maps "no
    /// `permit` applies" to a deny.
    #[deprecated(
        note = "use CedarEvaluator::new(), which evaluates in-process and passes the caller's attributes and groups"
    )]
    pub fn new_with_path(cedar_path: impl Into<String>) -> Self {
        Self {
            engine: Engine::Cli {
                path: cedar_path.into(),
                timeout: DEFAULT_TIMEOUT,
            },
            parsed: Mutex::new(HashMap::new()),
        }
    }

    /// For the deprecated CLI runner: how long `cedar authorize` may run
    /// before it's killed and the evaluation fails with
    /// [`agentstategraph_policy::external::TimedOut`]. An in-process
    /// evaluation has no process to kill, and ignores it.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if let Engine::Cli { timeout: t, .. } = &mut self.engine {
            *t = timeout;
        }
        self
    }

    /// The parsed policy set for `source`, kept by its text.
    fn policy_set(&self, source: &EvaluatorSource) -> Result<Arc<PolicySet>, ExternalError> {
        let text = match source {
            EvaluatorSource::Inline { body } => body.clone(),
            EvaluatorSource::FilePath { path } => std::fs::read_to_string(path).map_err(|e| {
                ExternalError::SourceResolution(format!(
                    "read cedar policies at {}: {e}",
                    path.display()
                ))
            })?,
            EvaluatorSource::CommitRef { .. } => return Err(commit_ref_unsupported()),
        };
        let mut parsed = self.parsed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = parsed.get(&text) {
            return Ok(Arc::clone(set));
        }
        let set = Arc::new(
            PolicySet::from_str(&text)
                .map_err(|e| ExternalError::Execution(format!("parse cedar policies: {e}")))?,
        );
        if parsed.len() >= KEPT_POLICY_SETS {
            parsed.clear();
        }
        parsed.insert(text, Arc::clone(&set));
        Ok(set)
    }

    fn decide(
        &self,
        source: &EvaluatorSource,
        situation: &Situation,
        action: &str,
        agent_id: &str,
        caller: Option<&CallContext>,
    ) -> Result<Decision, ExternalError> {
        let policies = self.policy_set(source)?;
        let entities = Entities::from_json_value(entities_json(agent_id, caller), None)
            .map_err(|e| ExternalError::Execution(format!("cedar entities: {e}")))?;
        let context =
            Context::from_json_value(serde_json::json!({ "situation": &situation.0 }), None)
                .map_err(|e| ExternalError::Execution(format!("cedar context: {e}")))?;
        let request = Request::new(
            uid("Agent", agent_id)?,
            uid("Action", action)?,
            uid("Situation", "default")?,
            context,
            None,
        )
        .map_err(|e| ExternalError::Execution(format!("cedar request: {e}")))?;
        let response = Authorizer::new().is_authorized(&request, &policies, &entities);

        // A forbid that couldn't be evaluated might have forbidden this.
        let failed_forbids: Vec<String> = response
            .diagnostics()
            .errors()
            .filter_map(|AuthorizationError::PolicyEvaluationError(e)| {
                let id = e.policy_id();
                (policies.policy(id).map(|p| p.effect()) == Some(Effect::Forbid))
                    .then(|| name_of(&policies, id))
            })
            .collect();
        if !failed_forbids.is_empty() {
            return Err(ExternalError::Execution(format!(
                "cedar forbid policies failed to evaluate: {}",
                failed_forbids.join(", ")
            )));
        }

        let mut decided_by: Vec<String> = response
            .diagnostics()
            .reason()
            .map(|id| name_of(&policies, id))
            .collect();
        decided_by.sort();
        Ok(match (response.decision(), decided_by.first()) {
            (cedar_policy::Decision::Allow, first) => Decision::Allow {
                matched_policy: first.cloned().unwrap_or_else(|| "cedar".into()),
                preconditions: vec![],
            },
            (cedar_policy::Decision::Deny, Some(first)) => Decision::Deny {
                matched_policy: first.clone(),
                reason: format!("forbidden by cedar policy {first}"),
            },
            (cedar_policy::Decision::Deny, None) => Decision::NoPolicyMatch,
        })
    }
}

impl Default for CedarEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalEvaluator for CedarEvaluator {
    fn kind(&self) -> &'static str {
        "cedar"
    }

    fn evaluate(
        &self,
        source: &EvaluatorSource,
        situation: &Situation,
        action: &str,
        agent_id: &str,
    ) -> Result<Decision, ExternalError> {
        match &self.engine {
            Engine::InProcess => self.decide(source, situation, action, agent_id, None),
            Engine::Cli { path, timeout } => {
                evaluate_cli(path, *timeout, source, situation, action, agent_id)
            }
        }
    }

    fn evaluate_as(
        &self,
        source: &EvaluatorSource,
        situation: &Situation,
        action: &str,
        caller: &CallContext,
    ) -> Result<Decision, ExternalError> {
        match &self.engine {
            Engine::InProcess => {
                self.decide(source, situation, action, &caller.agent_id, Some(caller))
            }
            Engine::Cli { .. } => self.evaluate(source, situation, action, &caller.agent_id),
        }
    }
}

/// `Type::"id"`, built without parsing, so any id is taken as it is.
fn uid(type_name: &str, id: &str) -> Result<EntityUid, ExternalError> {
    let type_name = EntityTypeName::from_str(type_name)
        .map_err(|e| ExternalError::Execution(format!("cedar entity type {type_name}: {e}")))?;
    Ok(EntityUid::from_type_name_and_id(
        type_name,
        EntityId::new(id),
    ))
}

/// A policy's `@id` annotation, else its id in the set.
fn name_of(policies: &PolicySet, id: &cedar_policy::PolicyId) -> String {
    policies
        .policy(id)
        .and_then(|p| p.annotation("id"))
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string())
}

/// The entities a request is evaluated against: the agent, and with a
/// caller, its principal and the principal's groups.
fn entities_json(agent_id: &str, caller: Option<&CallContext>) -> serde_json::Value {
    let entity = |type_name: &str, id: &str| serde_json::json!({ "type": type_name, "id": id });
    let Some(ctx) = caller else {
        return serde_json::json!([
            { "uid": entity("Agent", agent_id), "attrs": {}, "parents": [] }
        ]);
    };
    let mut attrs: serde_json::Map<String, serde_json::Value> = ctx
        .attributes
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(device) = &ctx.device {
        attrs.insert("device".into(), serde_json::Value::String(device.clone()));
    }
    let principal = ctx.principal();
    let groups: Vec<serde_json::Value> = ctx.groups.iter().map(|g| entity("Group", g)).collect();
    let mut entities = vec![
        serde_json::json!({
            "uid": entity("Agent", agent_id),
            "attrs": attrs,
            "parents": [entity("Principal", principal)],
        }),
        serde_json::json!({
            "uid": entity("Principal", principal),
            "attrs": {},
            "parents": groups,
        }),
    ];
    let mut seen = std::collections::BTreeSet::new();
    for group in &ctx.groups {
        if seen.insert(group) {
            entities.push(serde_json::json!({
                "uid": entity("Group", group),
                "attrs": {},
                "parents": [],
            }));
        }
    }
    serde_json::Value::Array(entities)
}

fn commit_ref_unsupported() -> ExternalError {
    ExternalError::SourceResolution(
        "commit_ref source not resolvable by the cedar runner; resolve via PolicyStore before \
         dispatch"
            .into(),
    )
}

/// The deprecated runner: write the policies, entities and request to
/// temporary files and run `cedar authorize` on them.
fn evaluate_cli(
    cedar_path: &str,
    timeout: Duration,
    source: &EvaluatorSource,
    situation: &Situation,
    action: &str,
    agent_id: &str,
) -> Result<Decision, ExternalError> {
    let write_temp = |suffix: &str, bytes: &[u8]| {
        let tmp = tempfile::Builder::new()
            .suffix(suffix)
            .tempfile()
            .map_err(|e| ExternalError::Execution(format!("tempfile ({suffix}): {e}")))?;
        std::fs::write(tmp.path(), bytes)
            .map_err(|e| ExternalError::Execution(format!("write {suffix}: {e}")))?;
        Ok::<_, ExternalError>(tmp)
    };
    // The temporary file lives until `cedar authorize` has read it.
    let (_policies_tmp, policies_path) = match source {
        EvaluatorSource::Inline { body } => {
            let tmp = write_temp(".cedar", body.as_bytes())?;
            let path = tmp.path().to_path_buf();
            (Some(tmp), path)
        }
        EvaluatorSource::FilePath { path } => (None, path.clone()),
        EvaluatorSource::CommitRef { .. } => return Err(commit_ref_unsupported()),
    };
    let serialize = |v: &serde_json::Value| {
        serde_json::to_vec(v).map_err(|e| ExternalError::Execution(format!("serialize: {e}")))
    };
    let entities_tmp = write_temp(
        ".entities.json",
        &serialize(&entities_json(agent_id, None))?,
    )?;
    let request = serde_json::json!({
        "principal": format!("Agent::\"{agent_id}\""),
        "action":    format!("Action::\"{action}\""),
        "resource":  "Situation::\"default\"",
        "context":   { "situation": &situation.0 },
    });
    let request_tmp = write_temp(".request.json", &serialize(&request)?)?;

    let child = Command::new(cedar_path)
        .arg("authorize")
        .arg("--policies")
        .arg(&policies_path)
        .arg("--entities")
        .arg(entities_tmp.path())
        .arg("--request-json")
        .arg(request_tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                ExternalError::Execution(format!("cedar binary not found at {cedar_path}: {e}"))
            } else {
                ExternalError::Execution(format!("failed to invoke {cedar_path}: {e}"))
            }
        })?;
    let output = wait_with_timeout(child, None, timeout)?;
    if !output.status.success() {
        return Err(ExternalError::Execution(format!(
            "cedar authorize exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|e| {
        ExternalError::Execution(format!(
            "parse cedar authorize output: {e} (stdout={})",
            String::from_utf8_lossy(&output.stdout)
        ))
    })?;
    let matched_policy: String = envelope
        .get("determining_policies")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| Some(v.to_string()))
        })
        .unwrap_or_else(|| "cedar".into());
    Ok(
        match envelope
            .get("decision")
            .and_then(|v| v.as_str())
            .unwrap_or("")
        {
            "Allow" => Decision::Allow {
                matched_policy,
                preconditions: vec![],
            },
            "Deny" => Decision::Deny {
                matched_policy,
                reason: "cedar authorize returned Deny".into(),
            },
            _ => Decision::NoPolicyMatch,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn inline(body: &str) -> EvaluatorSource {
        EvaluatorSource::Inline { body: body.into() }
    }

    fn situation(pairs: &[(&str, &str)]) -> Situation {
        Situation(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        )
    }

    fn alice() -> CallContext {
        CallContext::new("agent/a")
            .with_principal("human/alice")
            .with_groups(["team-a", "readers"])
            .with_attribute("role", serde_json::json!("editor"))
            .with_attribute("level", serde_json::json!(3))
            .with_device("laptop")
    }

    fn decide(src: &str, action: &str, caller: &CallContext, at: &[(&str, &str)]) -> Decision {
        CedarEvaluator::new()
            .evaluate_as(&inline(src), &situation(at), action, caller)
            .expect("cedar evaluation")
    }

    #[test]
    fn permits_by_group_principal_attribute_and_situation() {
        let ctx = alice();
        let at = [("namespace", "team-a"), ("path", "/x")];
        for policy in [
            r#"permit(principal in Group::"team-a", action, resource);"#,
            r#"permit(principal in Principal::"human/alice", action, resource);"#,
            r#"permit(principal == Agent::"agent/a", action, resource);"#,
            r#"permit(principal, action, resource) when { principal.role == "editor" && principal.level > 2 };"#,
            r#"permit(principal, action, resource) when { principal.device == "laptop" };"#,
            r#"permit(principal, action == Action::"write", resource) when { context.situation.namespace == "team-a" };"#,
        ] {
            assert!(
                matches!(decide(policy, "write", &ctx, &at), Decision::Allow { .. }),
                "{policy}"
            );
        }
        for policy in [
            r#"permit(principal in Group::"team-b", action, resource);"#,
            r#"permit(principal, action == Action::"read", resource);"#,
            r#"permit(principal, action, resource) when { context.situation.namespace == "team-b" };"#,
        ] {
            assert_eq!(
                decide(policy, "write", &ctx, &at),
                Decision::NoPolicyMatch,
                "no permit applies: {policy}"
            );
        }
    }

    #[test]
    fn a_forbid_denies_and_names_its_policy() {
        let src = r#"
            permit(principal, action, resource);
            @id("no-admin")
            forbid(principal, action == Action::"admin", resource)
                unless { principal in Group::"admins" };
        "#;
        let ctx = alice();
        match decide(src, "admin", &ctx, &[]) {
            Decision::Deny {
                matched_policy,
                reason,
            } => {
                assert_eq!(matched_policy, "no-admin");
                assert!(reason.contains("no-admin"), "{reason}");
            }
            other => panic!("expected Deny, got {other:?}"),
        }
        assert!(matches!(
            decide(src, "admin", &ctx.clone().with_groups(["admins"]), &[]),
            Decision::Allow { .. }
        ));
    }

    #[test]
    fn a_forbid_that_errors_fails_and_a_permit_that_errors_is_skipped() {
        let ctx = alice();
        // `clearance` isn't an attribute: the forbid can't be evaluated.
        let forbid = r#"
            permit(principal, action, resource);
            forbid(principal, action, resource) when { principal.clearance < 2 };
        "#;
        let err = CedarEvaluator::new()
            .evaluate_as(&inline(forbid), &situation(&[]), "read", &ctx)
            .expect_err("a forbid that errors fails the evaluation");
        assert!(matches!(err, ExternalError::Execution(_)), "{err:?}");

        let permit = r#"permit(principal, action, resource) when { principal.clearance > 2 };"#;
        assert_eq!(decide(permit, "read", &ctx, &[]), Decision::NoPolicyMatch);
    }

    #[test]
    fn without_a_caller_the_agent_has_no_attributes_or_groups() {
        let ev = CedarEvaluator::new();
        let by_group = inline(r#"permit(principal in Group::"team-a", action, resource);"#);
        assert_eq!(
            ev.evaluate(&by_group, &situation(&[]), "read", "agent/a")
                .unwrap(),
            Decision::NoPolicyMatch
        );
        let by_agent = inline(r#"permit(principal == Agent::"agent/a", action, resource);"#);
        assert!(matches!(
            ev.evaluate(&by_agent, &situation(&[]), "read", "agent/a")
                .unwrap(),
            Decision::Allow { .. }
        ));
    }

    #[test]
    fn ids_with_quotes_are_taken_as_they_are() {
        let ctx = CallContext::new(r#"agent/"quoted""#).with_groups([r#"a"b"#]);
        assert!(matches!(
            decide(
                r#"permit(principal in Group::"a\"b", action, resource);"#,
                "read",
                &ctx,
                &[]
            ),
            Decision::Allow { .. }
        ));
    }

    #[test]
    fn a_policy_set_is_parsed_once_and_bad_source_fails() {
        let ev = CedarEvaluator::new();
        let src = inline("permit(principal, action, resource);");
        for _ in 0..3 {
            ev.evaluate(&src, &situation(&[]), "read", "a").unwrap();
        }
        assert_eq!(ev.parsed.lock().unwrap().len(), 1);

        let err = ev
            .evaluate(&inline("permit(principal,"), &situation(&[]), "read", "a")
            .expect_err("unparseable policies");
        assert!(matches!(err, ExternalError::Execution(m) if m.contains("parse")));
    }

    #[test]
    fn file_sources_are_read_and_commit_refs_refused() {
        let dir = std::env::temp_dir().join(format!("asg-cedar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("policies.cedar");
        std::fs::write(&file, "permit(principal, action, resource);").unwrap();
        let ev = CedarEvaluator::new();
        let from_file = EvaluatorSource::FilePath { path: file.clone() };
        assert!(matches!(
            ev.evaluate(&from_file, &situation(&[]), "read", "a")
                .unwrap(),
            Decision::Allow { .. }
        ));
        std::fs::write(&file, r#"forbid(principal, action, resource);"#).unwrap();
        assert!(
            matches!(
                ev.evaluate(&from_file, &situation(&[]), "read", "a")
                    .unwrap(),
                Decision::Deny { .. }
            ),
            "a changed file is parsed again"
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let err = ev
            .evaluate(
                &EvaluatorSource::CommitRef {
                    path: "policy.cedar".into(),
                },
                &situation(&[]),
                "read",
                "a",
            )
            .expect_err("commit_ref must error");
        assert!(matches!(err, ExternalError::SourceResolution(m) if m.contains("commit_ref")));
    }

    #[test]
    #[allow(deprecated)]
    fn the_cli_runner_reports_a_missing_binary() {
        let ev = CedarEvaluator::new_with_path("/definitely/not/a/real/path/to/cedar-binary-xyzzy");
        let err = ev
            .evaluate(
                &inline("permit(principal, action, resource);"),
                &situation(&[]),
                "read",
                "alice",
            )
            .expect_err("missing binary must error");
        assert!(
            matches!(&err, ExternalError::Execution(m) if m.contains("cedar binary not found")),
            "{err:?}"
        );
    }
}
