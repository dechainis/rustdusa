//! Medusa's request validation (`validateAndTransformBody`, `validateAndTransformQuery`), the
//! `400 invalid_data` answers a route gives before its handler runs. Notes:
//! `rust/research/validation.md`.
//!
//! Medusa 2.23.1 validates with zod v4 through `zodValidator`
//! (`@medusajs/framework/dist/zod/zod-helpers.js`): the route's schema made strict
//! (`.strict()` on the top object), parsed, and on failure a `MedusaError(INVALID_DATA)` whose
//! message is `Invalid request: ` and the first three issues formatted by `formatError`, joined by
//! `; `. This module runs the same parse over a schema tree ([`Kind`], [`Object`]) generated from
//! Medusa's own `validators.js` by `tools/zod_schemas.js` ([`schemas`]), and formats the issues
//! the way `formatError` does, quirks included:
//!
//! - an issue's path is joined with `, ` (`create, 0, operator`);
//! - the received value is looked up in the body by path with `isObject`, which is false for
//!   arrays, so any issue under an array element finds `undefined`: its wrong type or wrong enum
//!   value is reported as `Field '<path>' is required`;
//! - values print as a template literal does (`[1, [2]]` → `1,2`, objects → `[object Object]`);
//! - checks (`min`, `gt`, `email`, refinements) run only when the value has no aborting issue
//!   (wrong type, enum value, union), unknown keys never abort, so an object's refinements still
//!   run next to an `Unrecognized fields` issue;
//! - a union passes with its first option without issues, takes the issues of its only
//!   non-aborted option, or fails with `formatUnionError`'s message.
//!
//! What the generator could not model ([`Kind::Opaque`], [`Check::Opaque`]: transforms,
//! preprocess, dates, other formats, unknown refinements), a number JavaScript would print in
//! another form, or a key JavaScript treats specially is [`Outcome::Unknown`]: the request goes to
//! Medusa.
//!
//! Besides [`layer`], route modules that validate after their own first steps call [`check`]
//! with a generated schema: the draft order and order writes ([`crate::admin::drafts::validate`]),
//! the MFA routes ([`crate::auth_mfa`]), uploads, product imports and customer exports
//! (`admin::files_exports`). Their former hand-written validators (`drafts::zod`,
//! `auth_mfa::zod`) were folded in here in batch 8.

pub(crate) mod schemas;

use crate::{Shared, admin_customers::admin_actor, auth_mfa::json_object, medusa_http};
use axum::{
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// A zod schema node, as `tools/zod_schemas.js` reads it from a zod v4 def.
pub(crate) enum Kind {
    /// `z.string()` and its checks.
    Str(&'static [Check]),
    /// `z.number()` and its checks (`.int()` is [`Check::SafeInt`]).
    Num(&'static [Check]),
    /// `z.boolean()`.
    Bool,
    /// `z.any()` / `z.unknown()`: anything but a missing key.
    Any,
    /// `z.enum(...)` / `z.nativeEnum(...)` of strings.
    Enum(&'static [&'static str]),
    /// `z.literal("...")`.
    Literal(&'static str),
    /// `z.array(item)` and its length checks.
    Array(&'static Kind, &'static [Check]),
    /// `z.record(z.string(), value)`.
    Record(&'static Kind),
    /// `.optional()`.
    Optional(&'static Kind),
    /// `.nullable()`.
    Nullable(&'static Kind),
    /// `.default(...)`: a missing key takes the default.
    Default(&'static Kind),
    /// `z.union([...])` (not a discriminated one).
    Union(&'static [Kind]),
    /// `z.object({...})`.
    Object(&'static Object),
    /// Checks on a wrapper (`z.any().optional().superRefine(...)`).
    Checked(&'static Kind, &'static [Check]),
    /// `z.preprocess((val) => val.trim(), inner)`: a string is trimmed, anything else (a missing
    /// key included) makes the transform throw, a `500` left to Medusa.
    Trimmed(&'static Kind),
    /// Anything else: a value here cannot be judged.
    Opaque,
}

/// What an object does with keys outside its shape.
// Every mode is handled; the generated schemas use the ones Medusa's validators have today.
#[allow(dead_code)]
pub(crate) enum Extra {
    /// Strips them (zod's default).
    Strip,
    /// `.strict()`: one `unrecognized_keys` issue.
    Strict,
    /// `.passthrough()`.
    Keep,
    /// A catchall schema: not judged.
    Opaque,
}

/// `z.object(shape)` with its unknown-key mode and its refinements.
pub(crate) struct Object {
    pub fields: &'static [(&'static str, Kind)],
    pub extra: Extra,
    pub checks: &'static [Check],
}

/// A zod check. All but [`Check::SafeInt`]'s type issue let the next checks run.
// Every check zod writes this way is handled, used by today's schemas or not.
#[allow(dead_code)]
pub(crate) enum Check {
    /// `.min(n)` on a string (UTF-16 units) or an array.
    MinLen(usize),
    /// `.max(n)` on a string or an array.
    MaxLen(usize),
    /// `.min(v)` / `.gte(v)` (inclusive) or `.gt(v)`, with `v` as JavaScript prints it.
    Above(f64, bool, &'static str),
    /// `.max(v)` / `.lte(v)` (inclusive) or `.lt(v)`.
    Below(f64, bool, &'static str),
    /// `.email()`, zod v4's regex.
    Email,
    /// `.int()`: a fraction is an aborting `invalid_type` of `int`.
    SafeInt,
    /// A `superRefine` refusing any defined value with this message (a removed property).
    Removed(&'static str),
    /// A refinement of the parsed object, with its message.
    Refine(fn(&Value) -> bool, &'static str),
    /// A check this port does not run.
    Opaque,
}

pub(crate) enum Outcome {
    Valid,
    Invalid(Response),
    Unknown,
}

/// A path segment of an issue.
#[derive(Clone)]
enum Seg {
    Key(String),
    Index(usize),
}

enum Code {
    /// `invalid_type`, with zod's `expected`.
    Type(&'static str),
    /// `invalid_value` of an enum or literal, with its values.
    Value(&'static [&'static str]),
    /// `invalid_union`: every option's issues, with full paths.
    Union(Vec<Issue>),
    TooSmall(String),
    TooBig(String),
    Keys(Vec<String>),
    /// A custom or format issue's own message.
    Message(&'static str),
}

struct Issue {
    path: Vec<Seg>,
    code: Code,
    /// zod's `continue !== true`.
    aborts: bool,
}

/// A value this port cannot judge.
struct Unknown;

type Run = Result<(), Unknown>;

fn push(out: &mut Vec<Issue>, path: &[Seg], code: Code, aborts: bool) {
    out.push(Issue {
        path: path.to_vec(),
        code,
        aborts,
    });
}

fn aborted(issues: &[Issue]) -> bool {
    issues.iter().any(|i| i.aborts)
}

/// zod v4's email pattern:
/// `^(?:[A-Za-z0-9_'+\-]+\.)*[A-Za-z0-9_'+\-]*[A-Za-z0-9_+-]@(?:[A-Za-z0-9][A-Za-z0-9\-]*\.)+[A-Za-z]{2,}$`.
fn email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let atom = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '+' | '-');
    let parts: Vec<&str> = local.split('.').collect();
    let (last, init) = parts.split_last().expect("split yields one part");
    let local_ok = init.iter().all(|p| !p.is_empty() && p.chars().all(atom))
        && !last.is_empty()
        && last.chars().all(atom)
        && !last.ends_with('\'');
    let labels: Vec<&str> = domain.split('.').collect();
    let (tld, hosts) = labels.split_last().expect("split yields one part");
    let domain_ok = !hosts.is_empty()
        && hosts.iter().all(|l| {
            l.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic());
    local_ok && domain_ok
}

const MAX_SAFE: f64 = 9007199254740991.0;

/// `checks` run on `v` (already of the right type), after the node's issues from `start`.
fn run_checks(
    checks: &[Check],
    v: Option<&Value>,
    path: &[Seg],
    out: &mut Vec<Issue>,
    start: usize,
) -> Run {
    for check in checks {
        if aborted(&out[start..]) {
            break;
        }
        match (check, v) {
            (Check::MinLen(n), Some(Value::String(s))) => {
                if s.encode_utf16().count() < *n {
                    push(out, path, Code::TooSmall(n.to_string()), false);
                }
            }
            (Check::MaxLen(n), Some(Value::String(s))) => {
                if s.encode_utf16().count() > *n {
                    push(out, path, Code::TooBig(n.to_string()), false);
                }
            }
            (Check::MinLen(n), Some(Value::Array(a))) => {
                if a.len() < *n {
                    push(out, path, Code::TooSmall(n.to_string()), false);
                }
            }
            (Check::MaxLen(n), Some(Value::Array(a))) => {
                if a.len() > *n {
                    push(out, path, Code::TooBig(n.to_string()), false);
                }
            }
            (Check::Email, Some(Value::String(s))) => {
                if !email(s) {
                    push(out, path, Code::Message("Invalid email address"), false);
                }
            }
            (Check::Above(bound, inclusive, printed), Some(Value::Number(n))) => {
                let x = n.as_f64().ok_or(Unknown)?;
                if if *inclusive { x < *bound } else { x <= *bound } {
                    push(out, path, Code::TooSmall((*printed).to_owned()), false);
                }
            }
            (Check::Below(bound, inclusive, printed), Some(Value::Number(n))) => {
                let x = n.as_f64().ok_or(Unknown)?;
                if if *inclusive { x > *bound } else { x >= *bound } {
                    push(out, path, Code::TooBig((*printed).to_owned()), false);
                }
            }
            (Check::SafeInt, Some(Value::Number(n))) => {
                let x = n.as_f64().ok_or(Unknown)?;
                if x.abs() > MAX_SAFE {
                    return Err(Unknown);
                }
                if x.fract() != 0.0 {
                    push(out, path, Code::Type("int"), true);
                }
            }
            (Check::Removed(message), v) => {
                if v.is_some() {
                    push(out, path, Code::Message(message), false);
                }
            }
            (Check::Refine(holds, message), Some(v)) => {
                if !holds(v) {
                    push(out, path, Code::Message(message), false);
                }
            }
            _ => return Err(Unknown),
        }
    }
    Ok(())
}

/// zod v4's length checks carry a `when` (the value has a `length`) instead of the abort test,
/// so they still run after a wrong type when the value is a string or an array: `items: ""`
/// on `z.array(...).min(1)` is both a wrong type and too small.
fn wrong_type_lengths(checks: &[Check], v: Option<&Value>, path: &[Seg], out: &mut Vec<Issue>) {
    let len = match v {
        Some(Value::String(s)) => s.encode_utf16().count(),
        Some(Value::Array(a)) => a.len(),
        _ => return,
    };
    for check in checks {
        match check {
            Check::MinLen(n) if len < *n => push(out, path, Code::TooSmall(n.to_string()), false),
            Check::MaxLen(n) if len > *n => push(out, path, Code::TooBig(n.to_string()), false),
            _ => {}
        }
    }
}

/// Parses `v` (`None`: the key is missing) with `kind`, adding its issues to `out`.
fn run(kind: &'static Kind, v: Option<&Value>, path: &mut Vec<Seg>, out: &mut Vec<Issue>) -> Run {
    let start = out.len();
    match kind {
        Kind::Opaque => return Err(Unknown),
        Kind::Trimmed(inner) => match v {
            // JavaScript's `trim` also strips U+FEFF, Rust's does not.
            Some(Value::String(s)) if !s.contains('\u{FEFF}') => {
                run(inner, Some(&Value::String(s.trim().to_owned())), path, out)?;
            }
            _ => return Err(Unknown),
        },
        Kind::Optional(inner) => {
            if v.is_some() {
                run(inner, v, path, out)?;
            }
        }
        Kind::Default(inner) => {
            if v.is_some() {
                run(inner, v, path, out)?;
            }
        }
        Kind::Nullable(inner) => {
            if !matches!(v, Some(Value::Null)) {
                run(inner, v, path, out)?;
            }
        }
        Kind::Checked(inner, checks) => {
            run(inner, v, path, out)?;
            run_checks(checks, v, path, out, start)?;
        }
        Kind::Str(checks) => match v {
            Some(Value::String(_)) => run_checks(checks, v, path, out, start)?,
            _ => {
                push(out, path, Code::Type("string"), true);
                wrong_type_lengths(checks, v, path, out);
            }
        },
        Kind::Num(checks) => match v {
            Some(Value::Number(_)) => run_checks(checks, v, path, out, start)?,
            _ => push(out, path, Code::Type("number"), true),
        },
        Kind::Bool => {
            if !matches!(v, Some(Value::Bool(_))) {
                push(out, path, Code::Type("boolean"), true);
            }
        }
        Kind::Any => {
            if v.is_none() {
                push(out, path, Code::Type("nonoptional"), true);
            }
        }
        Kind::Enum(values) => {
            if !matches!(v, Some(Value::String(s)) if values.contains(&s.as_str())) {
                push(out, path, Code::Value(values), true);
            }
        }
        Kind::Literal(value) => {
            if !matches!(v, Some(Value::String(s)) if s == value) {
                push(out, path, Code::Value(std::slice::from_ref(value)), true);
            }
        }
        Kind::Array(item, checks) => match v {
            Some(Value::Array(items)) => {
                for (i, e) in items.iter().enumerate() {
                    path.push(Seg::Index(i));
                    let r = run(item, Some(e), path, out);
                    path.pop();
                    r?;
                }
                run_checks(checks, v, path, out, start)?;
            }
            _ => {
                push(out, path, Code::Type("array"), true);
                wrong_type_lengths(checks, v, path, out);
            }
        },
        Kind::Record(value) => match v {
            Some(Value::Object(m)) => {
                for (k, e) in m {
                    path.push(Seg::Key(k.clone()));
                    let r = run(value, Some(e), path, out);
                    path.pop();
                    r?;
                }
            }
            _ => push(out, path, Code::Type("record"), true),
        },
        Kind::Object(object) => match v {
            Some(Value::Object(m)) => run_object(object, m, false, path, out)?,
            _ => push(out, path, Code::Type("object"), true),
        },
        Kind::Union(options) => {
            let mut results = Vec::with_capacity(options.len());
            for option in *options {
                let mut issues = Vec::new();
                run(option, v, path, &mut issues)?;
                if issues.is_empty() {
                    return Ok(());
                }
                results.push(issues);
            }
            let mut live = results.iter().filter(|r| !aborted(r));
            if let (Some(_), None) = (live.next(), live.next()) {
                let only = results.into_iter().find(|r| !aborted(r)).expect("one");
                out.extend(only);
            } else {
                let all = results.into_iter().flatten().collect();
                push(out, path, Code::Union(all), true);
            }
        }
    }
    Ok(())
}

/// An object's fields in shape order, its unknown keys, then its refinements. `strict` is the
/// top object, which `zodValidator` makes strict.
fn run_object(
    object: &'static Object,
    m: &Map<String, Value>,
    strict: bool,
    path: &mut Vec<Seg>,
    out: &mut Vec<Issue>,
) -> Run {
    let start = out.len();
    for (name, kind) in object.fields {
        path.push(Seg::Key((*name).to_owned()));
        let r = run(kind, m.get(*name), path, out);
        path.pop();
        r?;
    }
    let unknown = || {
        m.keys()
            .filter(|k| !object.fields.iter().any(|(name, _)| name == k))
            .cloned()
            .collect::<Vec<_>>()
    };
    match (&object.extra, strict) {
        (_, true) | (Extra::Strict, _) => {
            let keys = unknown();
            if !keys.is_empty() {
                push(out, path, Code::Keys(keys), false);
            }
        }
        (Extra::Opaque, false) => {
            if !unknown().is_empty() {
                return Err(Unknown);
            }
        }
        (Extra::Strip | Extra::Keep, false) => {}
    }
    // The object's value as its refinements see it: the parsed object. Only the fields read by
    // the refinements this port runs matter, and they are neither defaulted nor transformed.
    let value = Value::Object(m.clone());
    run_checks(object.checks, Some(&value), path, out, start)
}

/// Keys JavaScript resolves on every object (`Object.prototype`): a body holding one would be
/// read through the prototype by `formatError`'s lookups, or printed by a template literal.
const PROTOTYPE: [&str; 12] = [
    "constructor",
    "__proto__",
    "toString",
    "valueOf",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

fn plain(v: &Value) -> bool {
    match v {
        Value::Object(m) => m
            .iter()
            .all(|(k, v)| !PROTOTYPE.contains(&k.as_str()) && plain(v)),
        Value::Array(a) => a.iter().all(plain),
        _ => true,
    }
}

/// A number as JavaScript's `String(n)` writes it, for the numbers where Rust agrees.
fn js_number(n: &serde_json::Number) -> Option<String> {
    if let Some(i) = n.as_i64() {
        return (i.unsigned_abs() <= 1 << 53).then(|| i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return (u <= 1 << 53).then(|| u.to_string());
    }
    let f = n.as_f64()?;
    if f == 0.0 {
        return (!f.is_sign_negative()).then(|| "0".into());
    }
    if f.fract() == 0.0 {
        return (f.abs() <= MAX_SAFE).then(|| format!("{f:.0}"));
    }
    // Rust's shortest form is JavaScript's between 1e-6 and 1e21.
    (f.abs() >= 1e-6 && f.abs() < 1e21).then(|| f.to_string())
}

/// `${v}`: how a template literal prints a JSON value.
fn printed(v: &Value) -> Option<String> {
    Some(match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::Number(n) => js_number(n)?,
        Value::Object(_) => "[object Object]".into(),
        // `Array.prototype.join`: `null` elements print as nothing.
        Value::Array(a) => a
            .iter()
            .map(|e| match e {
                Value::Null => Some(String::new()),
                e => printed(e),
            })
            .collect::<Option<Vec<_>>>()?
            .join(","),
    })
}

/// `getValueFromBody`: the value at `path`, walking objects only (`isObject` is false for an
/// array, so nothing under an array element is found).
fn lookup<'a>(body: &'a Value, path: &[Seg]) -> Option<&'a Value> {
    let mut acc = body;
    for seg in path {
        let Value::Object(m) = acc else { return None };
        acc = match seg {
            Seg::Key(k) => m.get(k)?,
            Seg::Index(i) => m.get(&i.to_string())?,
        };
    }
    Some(acc)
}

fn joined(path: &[Seg]) -> String {
    path.iter()
        .map(|s| match s {
            Seg::Key(k) => k.clone(),
            Seg::Index(i) => i.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `formatInvalidType` over `issues`: `None` when no wrong-typed value is in the body.
fn invalid_type(issues: &[&Issue], body: &Value) -> Option<Option<String>> {
    let typed: Vec<&&Issue> = issues
        .iter()
        .filter(|i| matches!(i.code, Code::Type(_)))
        .collect();
    let expected: Vec<&str> = typed
        .iter()
        .filter(|i| lookup(body, &i.path).is_some())
        .map(|i| match i.code {
            Code::Type(e) => e,
            _ => unreachable!(),
        })
        .collect();
    let first = typed.first()?;
    if expected.is_empty() {
        return None;
    }
    let received = match lookup(body, &first.path) {
        Some(v) => printed(v),
        None => Some("undefined".into()),
    };
    Some(received.map(|r| {
        format!(
            "Expected type: '{}' for field '{}', got: '{r}'",
            expected.join(", "),
            joined(&first.path)
        )
    }))
}

/// `formatRequiredField`: the first wrong type or value whose value is not in the body.
fn required(issues: &[&Issue], body: &Value) -> Option<String> {
    issues
        .iter()
        .find(|i| {
            matches!(i.code, Code::Type(_) | Code::Value(_)) && lookup(body, &i.path).is_none()
        })
        .map(|i| format!("Field '{}' is required", joined(&i.path)))
}

/// One issue's message as `formatError` writes it (`None`: a value it would print otherwise).
fn message(issue: &Issue, body: &Value) -> Option<String> {
    let path = joined(&issue.path);
    Some(match &issue.code {
        Code::Type(_) => match invalid_type(&[issue], body) {
            Some(m) => m?,
            None => required(&[issue], body)?,
        },
        Code::Value(values) => match lookup(body, &issue.path) {
            None => format!("Field '{path}' is required"),
            Some(v) => format!(
                "Expected: '{}' for field '{path}', but got: '{}'",
                values.join(", "),
                printed(v)?
            ),
        },
        Code::Union(errors) => {
            let errors: Vec<&Issue> = errors.iter().collect();
            match invalid_type(&errors, body) {
                Some(m) => m?,
                None => required(&errors, body).unwrap_or_else(|| "Invalid input".into()),
            }
        }
        Code::TooSmall(min) => {
            format!("Value for field '{path}' too small, expected at least: '{min}'")
        }
        Code::TooBig(max) => format!("Value for field '{path}' too big, expected at most: '{max}'"),
        Code::Keys(keys) => format!("Unrecognized fields: '{}'", keys.join(", ")),
        Code::Message(m) => (*m).to_owned(),
    })
}

/// `zodValidator(schema, body)` on a parsed JSON object body.
pub(crate) fn check(body: &Map<String, Value>, schema: &'static Object) -> Outcome {
    let value = Value::Object(body.clone());
    if !plain(&value) {
        return Outcome::Unknown;
    }
    let mut issues = Vec::new();
    if run_object(schema, body, true, &mut Vec::new(), &mut issues).is_err() {
        return Outcome::Unknown;
    }
    if issues.is_empty() {
        return Outcome::Valid;
    }
    let Some(messages) = issues
        .iter()
        .take(3)
        .map(|i| message(i, &value))
        .collect::<Option<Vec<_>>>()
    else {
        return Outcome::Unknown;
    };
    Outcome::Invalid(invalid(&format!(
        "Invalid request: {}",
        messages.join("; ")
    )))
}

/// `zodValidator(schema, body)` for a schema that is not an object (a top-level union, which
/// `zodValidator` cannot make strict: its options keep their own unknown-key mode).
pub(crate) fn check_kind(body: &Value, schema: &'static Kind) -> Outcome {
    if !plain(body) {
        return Outcome::Unknown;
    }
    let mut issues = Vec::new();
    if run(schema, Some(body), &mut Vec::new(), &mut issues).is_err() {
        return Outcome::Unknown;
    }
    if issues.is_empty() {
        return Outcome::Valid;
    }
    let Some(messages) = issues
        .iter()
        .take(3)
        .map(|i| message(i, body))
        .collect::<Option<Vec<_>>>()
    else {
        return Outcome::Unknown;
    };
    Outcome::Invalid(invalid(&format!(
        "Invalid request: {}",
        messages.join("; ")
    )))
}

/// Medusa's `400 {"type": "invalid_data", "message": ...}`.
pub(crate) fn invalid(message: &str) -> Response {
    medusa_http::json(
        StatusCode::BAD_REQUEST,
        &json!({ "type": "invalid_data", "message": message }),
    )
}

/// The query as `validateAndTransformQuery` hands it to zod, when every parser reads it alike:
/// `key=value` pairs of plain characters (no escapes, `+`, brackets or dots, which `qs` and
/// `normalizeQuery` would turn into something else), each key once.
fn plain_query(query: Option<&str>) -> Option<Map<String, Value>> {
    let mut m = Map::new();
    let Some(q) = query else { return Some(m) };
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let odd = |s: &str| s.contains(['%', '+', '[', ']', '.', '=', '?', '#']);
        if k.is_empty() || odd(k) || odd(v) || PROTOTYPE.contains(&k) {
            return None;
        }
        if m.insert(k.to_owned(), Value::String(v.to_owned()))
            .is_some()
        {
            return None;
        }
    }
    Some(m)
}

/// `zodValidator(schema, query)` for a route's query schema.
pub(crate) fn check_query(query: Option<&str>, schema: &'static Object) -> Outcome {
    match plain_query(query) {
        Some(q) => check(&q, schema),
        None => Outcome::Unknown,
    }
}

/// The validation middlewares of an admin write, in Medusa's order (`authenticate`, then
/// `validateAndTransformBody(body)`, then `validateAndTransformQuery(query)` when the route has
/// one): the `400` when the request is a plain admin one (an admin bearer token, no cookie, a JSON
/// object body or none) that one of them refuses. `None` lets the route go on: a valid request,
/// or one this port cannot judge (the route then answers it or forwards it).
pub(crate) fn admin_write(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    schema: &'static Object,
    query: Option<&'static Object>,
) -> Option<Response> {
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    admin_actor(state, &parts.headers)?;
    let body = json_object(parts, body)?;
    match check(&body, schema) {
        Outcome::Invalid(answer) => return Some(answer),
        Outcome::Unknown => return None,
        Outcome::Valid => {}
    }
    match check_query(parts.uri.query(), query?) {
        Outcome::Invalid(answer) => Some(answer),
        Outcome::Valid | Outcome::Unknown => None,
    }
}

/// The admin writes validated here: Medusa's endpoint, its body schema, its query schema (`None`
/// for a route without `validateAndTransformQuery`). From the routes' `middlewares.js`.
const ROUTES: &[(&str, &Object, Option<&Object>)] = {
    use schemas::*;
    &[
        ("POST /admin/customers", &CUSTOMER_CREATE, Some(&Q_CUSTOMER)),
        (
            "POST /admin/customers/:id",
            &CUSTOMER_UPDATE,
            Some(&Q_CUSTOMER),
        ),
        (
            "POST /admin/customers/:id/addresses",
            &CUSTOMER_ADDRESS,
            Some(&Q_CUSTOMER),
        ),
        (
            "POST /admin/customers/:id/addresses/:address_id",
            &CUSTOMER_ADDRESS,
            Some(&Q_CUSTOMER),
        ),
        (
            "POST /admin/customers/:id/customer-groups",
            &LINK,
            Some(&Q_CUSTOMER),
        ),
        ("POST /admin/users/me", &USER_UPDATE, Some(&Q_USER)),
        ("POST /admin/users/:id", &USER_UPDATE, Some(&Q_USER)),
        ("POST /admin/invites", &INVITE_CREATE, Some(&Q_INVITE)),
        ("POST /admin/products", &PRODUCT_CREATE, Some(&Q_PRODUCT)),
        (
            "POST /admin/products/batch",
            &PRODUCTS_BATCH,
            Some(&Q_PRODUCT),
        ),
        (
            "POST /admin/products/:id",
            &PRODUCT_UPDATE,
            Some(&Q_PRODUCT),
        ),
        (
            "POST /admin/products/:id/variants",
            &VARIANT_CREATE,
            Some(&Q_PRODUCT),
        ),
        (
            "POST /admin/products/:id/variants/batch",
            &VARIANTS_BATCH,
            Some(&Q_VARIANT),
        ),
        (
            "POST /admin/products/:id/images/:image_id/variants/batch",
            &IMAGE_VARIANTS_BATCH,
            None,
        ),
        (
            "POST /admin/products/:id/variants/:variant_id/images/batch",
            &VARIANT_IMAGES_BATCH,
            None,
        ),
        (
            "POST /admin/products/:id/variants/:variant_id",
            &VARIANT_UPDATE,
            Some(&Q_PRODUCT),
        ),
        (
            "POST /admin/products/:id/options/batch",
            &PRODUCT_OPTIONS_LINK,
            Some(&Q_PRODUCT),
        ),
        (
            "POST /admin/products/:id/variants/inventory-items/batch",
            &VARIANT_ITEMS_BATCH,
            Some(&Q_VARIANT),
        ),
        (
            "POST /admin/products/:id/variants/:variant_id/inventory-items",
            &VARIANT_ITEM_CREATE,
            Some(&Q_VARIANT),
        ),
        (
            "POST /admin/products/:id/variants/:variant_id/inventory-items/:inventory_item_id",
            &VARIANT_ITEM_UPDATE,
            Some(&Q_VARIANT),
        ),
        ("POST /admin/product-tags", &TAG_CREATE, Some(&Q_TAG)),
        ("POST /admin/product-tags/:id", &TAG_UPDATE, Some(&Q_TAG)),
        ("POST /admin/product-types", &TYPE_CREATE, Some(&Q_TYPE)),
        ("POST /admin/product-types/:id", &TYPE_UPDATE, Some(&Q_TYPE)),
        (
            "POST /admin/collections",
            &COLLECTION_CREATE,
            Some(&Q_COLLECTION),
        ),
        (
            "POST /admin/collections/:id",
            &COLLECTION_UPDATE,
            Some(&Q_COLLECTION),
        ),
        (
            "POST /admin/collections/:id/products",
            &LINK,
            Some(&Q_COLLECTION),
        ),
        (
            "POST /admin/product-categories",
            &CATEGORY_CREATE,
            Some(&Q_CATEGORY),
        ),
        (
            "POST /admin/product-categories/:id",
            &CATEGORY_UPDATE,
            Some(&Q_CATEGORY),
        ),
        (
            "POST /admin/product-categories/:id/products",
            &LINK,
            Some(&Q_CATEGORY),
        ),
        (
            "POST /admin/product-options",
            &OPTION_CREATE,
            Some(&Q_OPTION),
        ),
        (
            "POST /admin/product-options/:id",
            &OPTION_UPDATE,
            Some(&Q_OPTION),
        ),
        (
            "POST /admin/product-options/:id/values/:value_id",
            &OPTION_VALUE_UPDATE,
            Some(&Q_OPTION_VALUE),
        ),
        ("POST /admin/inventory-items", &ITEM_CREATE, Some(&Q_ITEM)),
        (
            "POST /admin/inventory-items/location-levels/batch",
            &LEVELS_BATCH,
            None,
        ),
        (
            "POST /admin/inventory-items/:id",
            &ITEM_UPDATE,
            Some(&Q_ITEM),
        ),
        (
            "POST /admin/inventory-items/:id/location-levels",
            &LEVEL_CREATE,
            Some(&Q_ITEM),
        ),
        (
            "POST /admin/inventory-items/:id/location-levels/batch",
            &ITEM_LEVELS_BATCH,
            Some(&Q_LEVEL),
        ),
        (
            "POST /admin/inventory-items/:id/location-levels/:location_id",
            &LEVEL_UPDATE,
            Some(&Q_ITEM),
        ),
        (
            "POST /admin/stock-locations",
            &LOCATION_CREATE,
            Some(&Q_LOCATION),
        ),
        (
            "POST /admin/stock-locations/:id",
            &LOCATION_UPDATE,
            Some(&Q_LOCATION),
        ),
        (
            "POST /admin/stock-locations/:id/fulfillment-sets",
            &LOCATION_FULFILLMENT_SET,
            Some(&Q_LOCATION),
        ),
        (
            "POST /admin/stock-locations/:id/sales-channels",
            &LINK,
            Some(&Q_LOCATION),
        ),
        (
            "POST /admin/stock-locations/:id/fulfillment-providers",
            &LINK,
            Some(&Q_LOCATION),
        ),
        ("POST /admin/regions", &REGION_CREATE, Some(&Q_REGION)),
        ("POST /admin/regions/:id", &REGION_UPDATE, Some(&Q_REGION)),
        ("POST /admin/tax-rates", &TAX_RATE_CREATE, Some(&Q_TAX_RATE)),
        (
            "POST /admin/tax-rates/:id",
            &TAX_RATE_UPDATE,
            Some(&Q_TAX_RATE),
        ),
        (
            "POST /admin/tax-rates/:id/rules",
            &TAX_RATE_RULE,
            Some(&Q_TAX_RATE),
        ),
        (
            "POST /admin/return-reasons",
            &RETURN_REASON_CREATE,
            Some(&Q_RETURN_REASON),
        ),
        (
            "POST /admin/return-reasons/:id",
            &RETURN_REASON_UPDATE,
            Some(&Q_RETURN_REASON),
        ),
        (
            "POST /admin/shipping-options",
            &SHIPPING_OPTION_CREATE,
            Some(&Q_SHIPPING_OPTION),
        ),
        (
            "POST /admin/shipping-options/:id",
            &SHIPPING_OPTION_UPDATE,
            Some(&Q_SHIPPING_OPTION),
        ),
        (
            "POST /admin/shipping-options/:id/rules/batch",
            &SHIPPING_OPTION_RULES_BATCH,
            Some(&Q_SHIPPING_OPTION_RULE),
        ),
        (
            "POST /admin/promotions",
            &PROMOTION_CREATE,
            Some(&Q_PROMOTION),
        ),
        (
            "POST /admin/promotions/:id",
            &PROMOTION_UPDATE,
            Some(&Q_PROMOTION),
        ),
        (
            "POST /admin/promotions/:id/rules/batch",
            &PROMOTION_RULES_BATCH,
            Some(&Q_PROMOTION_RULE),
        ),
        (
            "POST /admin/promotions/:id/target-rules/batch",
            &PROMOTION_RULES_BATCH,
            Some(&Q_PROMOTION_RULE),
        ),
        (
            "POST /admin/promotions/:id/buy-rules/batch",
            &PROMOTION_RULES_BATCH,
            Some(&Q_PROMOTION_RULE),
        ),
        (
            "POST /admin/fulfillment-sets/:id/service-zones",
            &SERVICE_ZONE_CREATE,
            Some(&Q_FULFILLMENT_SET),
        ),
        (
            "POST /admin/fulfillment-sets/:id/service-zones/:zone_id",
            &SERVICE_ZONE_UPDATE,
            Some(&Q_FULFILLMENT_SET),
        ),
        (
            "POST /admin/payments/:id/capture",
            &PAYMENT_CAPTURE,
            Some(&Q_PAYMENT),
        ),
        // configuration (batch 8): no query validators.
        ("POST /admin/layouts/:zone/configuration", &LAYOUT_SET, None),
        ("POST /admin/translations/batch", &TRANSLATIONS_BATCH, None),
        (
            "POST /admin/translations/settings/batch",
            &TRANSLATION_SETTINGS_BATCH,
            None,
        ),
        ("POST /admin/search-indexes/:id/reindex", &SEARCH_REINDEX, None),
        // workflow engine routes (batch 8)
        (
            "POST /admin/workflows-executions/:workflow_id/run",
            &WORKFLOW_RUN,
            None,
        ),
        (
            "POST /admin/workflows-executions/:workflow_id/steps/success",
            &WORKFLOW_STEP,
            None,
        ),
        (
            "POST /admin/workflows-executions/:workflow_id/steps/failure",
            &WORKFLOW_STEP,
            None,
        ),
        // customers and inventory depth (batch 8)
        (
            "POST /admin/customer-groups",
            &CUSTOMER_GROUP_CREATE,
            Some(&Q_CUSTOMER_GROUP),
        ),
        (
            "POST /admin/customer-groups/:id",
            &CUSTOMER_GROUP_UPDATE,
            Some(&Q_CUSTOMER_GROUP),
        ),
        (
            "POST /admin/customer-groups/:id/customers",
            &LINK,
            Some(&Q_CUSTOMER_GROUP),
        ),
        (
            "POST /admin/refund-reasons",
            &REFUND_REASON_CREATE,
            Some(&Q_REFUND_REASONS),
        ),
        (
            "POST /admin/refund-reasons/:id",
            &REFUND_REASON_UPDATE,
            Some(&Q_REFUND_REASON),
        ),
        (
            "POST /admin/reservations",
            &RESERVATION_CREATE,
            Some(&Q_RESERVATION),
        ),
        (
            "POST /admin/reservations/:id",
            &RESERVATION_UPDATE,
            Some(&Q_RESERVATION),
        ),
        (
            "POST /admin/tax-regions",
            &TAX_REGION_CREATE,
            Some(&Q_TAX_REGIONS),
        ),
        (
            "POST /admin/tax-regions/:id",
            &TAX_REGION_UPDATE,
            Some(&Q_TAX_REGIONS),
        ),
        (
            "POST /admin/shipping-profiles",
            &SHIPPING_PROFILE_CREATE,
            Some(&Q_SHIPPING_PROFILES),
        ),
        (
            "POST /admin/shipping-profiles/:id",
            &SHIPPING_PROFILE_UPDATE,
            Some(&Q_SHIPPING_PROFILE),
        ),
        // order change confirmations (batch 8): claims, exchanges, returns, order edits
        ("POST /admin/claims", &CLAIM_CREATE, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/claim-items", &CLAIM_ITEMS, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/claim-items/:action_id", &CLAIM_ITEM_ACTION, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/inbound/items", &CLAIM_INBOUND_ITEMS, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/inbound/items/:action_id", &CLAIM_ITEM_ACTION, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/inbound/shipping-method", &CLAIM_SHIPPING, Some(&Q_CLAIM)),
        (
            "POST /admin/claims/:id/inbound/shipping-method/:action_id",
            &CLAIM_SHIPPING_ACTION,
            Some(&Q_CLAIM),
        ),
        ("POST /admin/claims/:id/outbound/items", &CLAIM_OUTBOUND_ITEMS, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/outbound/items/:action_id", &CLAIM_ITEM_ACTION, Some(&Q_CLAIM)),
        ("POST /admin/claims/:id/outbound/shipping-method", &CLAIM_SHIPPING, Some(&Q_CLAIM)),
        (
            "POST /admin/claims/:id/outbound/shipping-method/:action_id",
            &CLAIM_SHIPPING_ACTION,
            Some(&Q_CLAIM),
        ),
        ("POST /admin/claims/:id/cancel", &CLAIM_CANCEL, Some(&Q_CLAIM)),
        ("POST /admin/exchanges", &EXCHANGE_CREATE, Some(&Q_EXCHANGE)),
        ("POST /admin/exchanges/:id/inbound/items", &EXCHANGE_INBOUND_ITEMS, Some(&Q_EXCHANGE)),
        (
            "POST /admin/exchanges/:id/inbound/items/:action_id",
            &EXCHANGE_INBOUND_ITEM_ACTION,
            Some(&Q_EXCHANGE),
        ),
        ("POST /admin/exchanges/:id/inbound/shipping-method", &EXCHANGE_SHIPPING, Some(&Q_EXCHANGE)),
        (
            "POST /admin/exchanges/:id/inbound/shipping-method/:action_id",
            &EXCHANGE_SHIPPING_ACTION,
            Some(&Q_EXCHANGE),
        ),
        ("POST /admin/exchanges/:id/outbound/items", &EXCHANGE_OUTBOUND_ITEMS, Some(&Q_EXCHANGE)),
        (
            "POST /admin/exchanges/:id/outbound/items/:action_id",
            &EXCHANGE_OUTBOUND_ITEM_ACTION,
            Some(&Q_EXCHANGE),
        ),
        ("POST /admin/exchanges/:id/outbound/shipping-method", &EXCHANGE_SHIPPING, Some(&Q_EXCHANGE)),
        (
            "POST /admin/exchanges/:id/outbound/shipping-method/:action_id",
            &EXCHANGE_SHIPPING_ACTION,
            Some(&Q_EXCHANGE),
        ),
        ("POST /admin/exchanges/:id/cancel", &EXCHANGE_CANCEL, Some(&Q_EXCHANGE)),
        ("POST /admin/returns", &RETURN_CREATE, Some(&Q_RETURN)),
        ("POST /admin/returns/:id", &RETURN_UPDATE, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/request-items", &RETURN_REQUEST_ITEMS, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/request-items/:action_id", &RETURN_ITEM_ACTION, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/shipping-method", &RETURN_SHIPPING, Some(&Q_RETURN)),
        (
            "POST /admin/returns/:id/shipping-method/:action_id",
            &RETURN_SHIPPING_ACTION,
            Some(&Q_RETURN),
        ),
        ("POST /admin/returns/:id/request", &RETURN_CONFIRM, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/cancel", &RETURN_CANCEL, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/receive", &RETURN_RECEIVE, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/receive/confirm", &RETURN_CONFIRM, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/receive-items", &RETURN_RECEIVE_ITEMS, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/receive-items/:action_id", &RETURN_ITEM_ACTION, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/dismiss-items", &RETURN_RECEIVE_ITEMS, Some(&Q_RETURN)),
        ("POST /admin/returns/:id/dismiss-items/:action_id", &RETURN_ITEM_ACTION, Some(&Q_RETURN)),
        ("POST /admin/order-edits", &ORDER_EDIT_CREATE, None),
        ("POST /admin/order-edits/:id/items", &ORDER_EDIT_ADD_ITEMS, None),
        ("POST /admin/order-edits/:id/items/:action_id", &ORDER_EDIT_ITEM_ACTION, None),
        ("POST /admin/order-edits/:id/items/item/:item_id", &ORDER_EDIT_ITEM_QUANTITY, None),
        ("POST /admin/order-edits/:id/shipping-method", &ORDER_EDIT_SHIPPING, None),
        (
            "POST /admin/order-edits/:id/shipping-method/:action_id",
            &ORDER_EDIT_SHIPPING_ACTION,
            None,
        ),
        ("POST /admin/order-edits/:id/request", &ORDER_EDIT_REQUEST, None),
        // pricing: campaigns, price lists, order transfers and fulfillments
        ("POST /admin/campaigns", &CAMPAIGN_CREATE, Some(&Q_CAMPAIGN)),
        (
            "POST /admin/campaigns/:id",
            &CAMPAIGN_UPDATE,
            Some(&Q_CAMPAIGN),
        ),
        (
            "POST /admin/campaigns/:id/promotions",
            &LINK,
            Some(&Q_CAMPAIGN),
        ),
        (
            "POST /admin/price-lists",
            &PRICE_LIST_CREATE,
            Some(&Q_PRICE_LISTS),
        ),
        (
            "POST /admin/price-lists/:id",
            &PRICE_LIST_UPDATE,
            Some(&Q_PRICE_LIST),
        ),
        (
            "POST /admin/price-lists/:id/products",
            &PRICE_LIST_PRODUCTS,
            Some(&Q_PRICE_LIST),
        ),
        (
            "POST /admin/price-lists/:id/prices/batch",
            &PRICE_LIST_PRICES_BATCH,
            Some(&Q_PRICE_LIST_PRICE),
        ),
        (
            "POST /admin/orders/:id/transfer",
            &ORDER_TRANSFER,
            Some(&Q_ORDER),
        ),
        (
            "POST /admin/orders/:id/transfer/guest",
            &ORDER_TRANSFER_GUEST,
            Some(&Q_ORDER),
        ),
        (
            "POST /admin/orders/:id/fulfillments",
            &ORDER_FULFILLMENT,
            Some(&Q_ORDER),
        ),
    ]
};

/// Medusa's endpoints (`rust/app/medusa-routes.json`), split into method and path segments.
fn endpoints() -> &'static [(String, Vec<String>, String)] {
    static ENDPOINTS: std::sync::OnceLock<Vec<(String, Vec<String>, String)>> =
        std::sync::OnceLock::new();
    ENDPOINTS.get_or_init(|| {
        let routes: Value = serde_json::from_str(include_str!("../medusa-routes.json"))
            .expect("medusa-routes.json");
        routes["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .filter_map(|e| {
                let e = e.as_str()?;
                let (method, path) = e.split_once(' ')?;
                let segments = path.split('/').skip(1).map(str::to_owned).collect();
                Some((method.to_owned(), segments, e.to_owned()))
            })
            .collect()
    })
}

/// The Medusa endpoint a request reaches, as its router picks it: of the endpoints whose
/// segments match (literals case-insensitively, as Express does), the one with a literal where
/// the others have a parameter, leftmost first. `None` for a path this port does not read alike
/// (escapes, empty segments, a literal matched only in another case).
fn endpoint(method: &str, path: &str) -> Option<&'static str> {
    if path.contains('%') {
        return None;
    }
    let segments: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    let matches = |pattern: &[String]| {
        pattern.len() == segments.len()
            && pattern
                .iter()
                .zip(&segments)
                .all(|(p, s)| p.starts_with(':') || p.eq_ignore_ascii_case(s))
    };
    let rank =
        |pattern: &[String]| -> Vec<bool> { pattern.iter().map(|p| !p.starts_with(':')).collect() };
    let (_, pattern, name) = endpoints()
        .iter()
        .filter(|(m, p, _)| m == method && matches(p))
        .max_by(|a, b| rank(&a.1).cmp(&rank(&b.1)))?;
    let exact = pattern
        .iter()
        .zip(&segments)
        .all(|(p, s)| p.starts_with(':') || p == s);
    exact.then_some(name.as_str())
}

/// Medusa's JSON body parser limit for these routes (`express.json()`'s default `100kb`).
const BODY_LIMIT: usize = 100 * 1024;

/// A router layer running the validation middlewares of the admin writes in [`ROUTES`] before
/// any handler (Medusa runs them before the route): their `400` when [`admin_write`] gives one;
/// otherwise the request goes on, its body untouched, to the route (Rust's or Medusa's).
pub(crate) async fn layer(
    axum::extract::State(state): axum::extract::State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let route = endpoint(req.method().as_str(), req.uri().path())
        .and_then(|e| ROUTES.iter().find(|(name, _, _)| *name == e));
    let Some((_, schema, query)) = route else {
        return next.run(req).await;
    };
    // A body is read only when its declared length is within the parser's limit (a longer or
    // unannounced one goes on untouched).
    let length = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    let readable = match length {
        Some(n) => n <= BODY_LIMIT,
        None => !req.headers().contains_key(header::TRANSFER_ENCODING),
    };
    if !readable
        || req.headers().contains_key(header::COOKIE)
        || admin_actor(&state, req.headers()).is_none()
    {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, BODY_LIMIT).await else {
        // The same answer as the routes that read a body (`auth_routes::with_body`).
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    if let Some(answer) = admin_write(&state, &parts, &bytes, schema, *query) {
        return answer;
    }
    next.run(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
    .await
}

/// The refinements of the schemas in [`schemas`], on the parsed object.
pub(crate) mod refines {
    use serde_json::Value;

    fn defined(v: &Value, key: &str) -> bool {
        v.get(key).is_some()
    }

    /// JavaScript truthiness of a parsed value (`undefined` for a missing key).
    fn truthy(v: Option<&Value>) -> bool {
        match v {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
            Some(_) => true,
        }
    }

    /// `AdminCreateShippingOption`: `isDefined(type_id) !== isDefined(type)`.
    pub fn exactly_one_type(v: &Value) -> bool {
        defined(v, "type_id") != defined(v, "type")
    }

    /// `AdminUpdateShippingOption`: not both of `type` and `type_id`.
    pub fn at_most_one_type(v: &Value) -> bool {
        !(defined(v, "type_id") && defined(v, "type"))
    }

    /// `promoRefinement`: not both a campaign and a campaign id; a `buyget` promotion with buy
    /// rules and both quantities defined.
    pub fn promotion(v: &Value) -> bool {
        if truthy(v.get("campaign")) && truthy(v.get("campaign_id")) {
            return false;
        }
        if v.get("type").and_then(Value::as_str) == Some("buyget") {
            let method = v.get("application_method");
            let rules = method
                .and_then(|m| m.get("buy_rules"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            return rules > 0
                && method.is_some_and(|m| defined(m, "apply_to_quantity"))
                && method.is_some_and(|m| defined(m, "buy_rules_min_quantity"));
        }
        true
    }

    /// Automatic promotions cannot have a limit.
    pub fn automatic_limit(v: &Value) -> bool {
        !(truthy(v.get("is_automatic")) && !matches!(v.get("limit"), None | Some(Value::Null)))
    }

    /// `AdminAddDraftOrderItems`' `items`: `items.every((item) => item.variant_id || item.title)`.
    pub fn variant_or_title(v: &Value) -> bool {
        v.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|i| truthy(i.get("variant_id")) || truthy(i.get("title")))
        })
    }

    /// `AdminCreateTaxRegion`: `data.parent_id || data.provider_id`.
    pub fn parent_or_provider(v: &Value) -> bool {
        truthy(v.get("parent_id")) || truthy(v.get("provider_id"))
    }
}

#[cfg(test)]
mod tests;
