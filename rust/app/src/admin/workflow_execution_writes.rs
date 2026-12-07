//! `POST /admin/workflows-executions/:workflow_id/steps/success` and `.../steps/failure`
//! (`api/admin/workflows-executions/[workflow_id]/steps/*/route.js`): the workflow engine's
//! `setStepSuccess` / `setStepFailure` for an async step; and `POST .../:workflow_id/run`. See
//! `rust/research/admin-return-writes.md` (last section) and `rust/research/workflows.md`.
//!
//! The validators' 400s of the three routes come first, from `validation::layer` (the schemas
//! `WORKFLOW_RUN` and `WORKFLOW_STEP`); the `action` of a step body (a `z.preprocess`) is judged
//! here.
//!
//! The body goes through `validateAndTransformBody(AdminCreateWorkflowsAsyncResponse)`:
//! `{ transaction_id: string, step_id: string, response?: any, compensate_input?: any, action?:
//! "invoke" | "compensate" }`, strict at the top level, `action` lower-cased first
//! (`z.preprocess`). Ported refusals of the validator (seen on Medusa 2.23.1):
//! - missing ids: `400 invalid_data Invalid request: Field 'transaction_id' is required; Field
//!   'step_id' is required` (each one present is left out);
//! - an `action` (a string) that is neither: `400 invalid_data Invalid request: Expected:
//!   'invoke, compensate' for field 'action', but got: '<the value sent>'`.
//!
//! A valid body always fails in Medusa 2.23.1 with the generic
//! `500 unknown_error An unknown error occurred.`, writing nothing: an unregistered workflow
//! throws `Workflow with id "<id>" not found.` (a plain `Error`), and a registered one throws
//! a `TypeError` while building its runner (`createMedusaContainer({}, req.scope)` calls
//! `req.scope.createScope`, which the request scope does not have), before the transaction is
//! looked up. Both are ported.
//!
//! The routes have no query validator: a query string is never read.
//!
//! `run` (`workflowEngineService.run(workflow_id, { input, transactionId, context })`): a
//! workflow id `MedusaWorkflow` does not know answers `404 not_found Workflow with id "<id>" not
//! found.`, before anything is written or published. The registered ids are read from
//! `medusa-config.json` (`workflows`, dumped from the deployment by `dump-config.ts`).
//!
//! Left to Medusa: an `action` with other validator errors, a cookie, a path with escapes, and
//! running a registered workflow (the workflow engine itself is not ported).

use super::admin_user;
use super::writes::{error, object_body};
use crate::{Shared, auth_routes::with_body, medusa_http, validation};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// What the validator and the route do with a body.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// A 400 with this message.
    Invalid(String),
    /// Valid: the engine's 500.
    Fails,
}

const KEYS: [&str; 5] = [
    "transaction_id",
    "step_id",
    "response",
    "compensate_input",
    "action",
];

/// The outcome for `body`, `None` for what is not judged here.
fn judge(body: &Map<String, Value>) -> Option<Outcome> {
    if body.keys().any(|k| !KEYS.contains(&k.as_str())) {
        return None;
    }
    for key in ["transaction_id", "step_id"] {
        if body.get(key).is_some_and(|v| !v.is_string()) {
            return None;
        }
    }
    let bad_action = match body.get("action") {
        None => None,
        Some(Value::String(s)) => {
            let lower = s.to_lowercase();
            (lower != "invoke" && lower != "compensate").then(|| s.clone())
        }
        Some(_) => return None,
    };
    let missing: Vec<String> = ["transaction_id", "step_id"]
        .iter()
        .filter(|k| !body.contains_key(**k))
        .map(|k| format!("Field '{k}' is required"))
        .collect();
    match (missing.is_empty(), bad_action) {
        (true, None) => Some(Outcome::Fails),
        (true, Some(got)) => Some(Outcome::Invalid(format!(
            "Invalid request: Expected: 'invoke, compensate' for field 'action', but got: '{got}'"
        ))),
        (false, None) => Some(Outcome::Invalid(format!(
            "Invalid request: {}",
            missing.join("; ")
        ))),
        (false, Some(_)) => None,
    }
}

/// `steps/success` and `steps/failure`: the same validator and the same failure.
pub async fn step(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "admin workflow step", |s, p, b| async move {
        answer(&s, &p, &b).await
    })
    .await
}

async fn answer(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
) -> Result<Option<Response>, sqlx::Error> {
    if parts.headers.contains_key(header::COOKIE) {
        return Ok(None);
    }
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some(outcome) = judge(&body) else {
        return Ok(None);
    };
    if admin_user(state, &parts.headers).await.is_none() {
        return Ok(None);
    }
    Ok(Some(match outcome {
        Outcome::Invalid(message) => error(400, "invalid_data", message),
        Outcome::Fails => medusa_http::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "code": "unknown_error", "type": "unknown_error", "message": "An unknown error occurred." }),
        ),
    }))
}

/// `POST /admin/workflows-executions/:workflow_id/run`.
pub async fn run(
    State(state): State<Shared>,
    Path(workflow_id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin workflow run", |s, p, b| async move {
        Ok(run_answer(&s, &p, &b, &workflow_id).await)
    })
    .await
}

async fn run_answer(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    workflow_id: &str,
) -> Option<Response> {
    if parts.headers.contains_key(header::COOKIE) || parts.uri.path().contains('%') {
        return None;
    }
    let body = object_body(parts, body)?;
    if !matches!(
        validation::check(&body, &validation::schemas::WORKFLOW_RUN),
        validation::Outcome::Valid
    ) {
        return None;
    }
    if crate::config::get()?.workflow_registered(workflow_id)? {
        return None;
    }
    admin_user(state, &parts.headers).await?;
    Some(error(
        404,
        "not_found",
        format!("Workflow with id \"{workflow_id}\" not found."),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(v: Value) -> Option<Outcome> {
        judge(v.as_object().unwrap())
    }

    #[test]
    fn bodies_as_medusa_judges_them() {
        assert_eq!(
            of(json!({})),
            Some(Outcome::Invalid(
                "Invalid request: Field 'transaction_id' is required; Field 'step_id' is required"
                    .into()
            ))
        );
        assert_eq!(
            of(json!({"transaction_id": "t"})),
            Some(Outcome::Invalid(
                "Invalid request: Field 'step_id' is required".into()
            ))
        );
        assert_eq!(
            of(json!({"transaction_id": "t", "step_id": "s", "action": "Bogus"})),
            Some(Outcome::Invalid(
                "Invalid request: Expected: 'invoke, compensate' for field 'action', but got: 'Bogus'"
                    .into()
            ))
        );
        assert_eq!(
            of(
                json!({"transaction_id": "t", "step_id": "s", "action": "COMPENSATE", "response": 1})
            ),
            Some(Outcome::Fails)
        );
        assert_eq!(
            of(json!({"transaction_id": "t", "step_id": "s", "x": 1})),
            None
        );
        assert_eq!(of(json!({"transaction_id": 5, "step_id": "s"})), None);
        assert_eq!(of(json!({"step_id": "s", "action": "x"})), None);
    }
}
