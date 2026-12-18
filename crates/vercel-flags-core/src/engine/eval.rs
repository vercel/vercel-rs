//! Flag evaluation, ported from `evaluate.ts` in `@vercel/flags-core`.
//!
//! Where the TypeScript engine throws, evaluation returns an [`Invalid`]
//! error (the caller serves the default); where it returns an error result,
//! [`Resolved::Error`] carries the message.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::Value;

use super::js::{self, JsValue};
use super::model::{
    Comparator, Condition, EnvConfig, FlagDef, Lhs, Outcome, Path, PathKey, Segment, SegmentEntry,
    SegmentOutcome, TargetList,
};
use crate::Reason;

/// Bucket space for traffic splitting: xxHash32 returns `2^32` values.
const HASH_SPACE: f64 = 4_294_967_296.0;
/// Denominator for rollout slots and segment `passPromille`.
const PROMILLE_SCALE: f64 = 100_000.0;
/// Inputs longer than this (in UTF-16 code units) never match a regex.
const MAX_REGEX_INPUT_LENGTH: usize = 10_000;
/// Segments referencing segments are followed at most this deep; deeper (or
/// cyclic) references fail the evaluation instead of overflowing the stack.
const MAX_SEGMENT_DEPTH: usize = 32;

/// Why an evaluation could not be completed; the caller serves the default.
#[derive(Debug, PartialEq)]
pub(crate) struct Invalid(pub(crate) String);

/// The result of evaluating a definition.
#[derive(Debug, PartialEq)]
pub(crate) enum Resolved {
    /// A variant was selected.
    Variant { index: usize, reason: Reason },
    /// An error result: the default is served with this message.
    Error(String),
}

pub(crate) struct Params<'a> {
    pub(crate) def: &'a FlagDef,
    pub(crate) entities: &'a Value,
    pub(crate) segments: &'a HashMap<String, SegmentEntry>,
    /// Milliseconds since the epoch, for rollouts.
    pub(crate) now_ms: f64,
}

// @lat: [[flags#Evaluation Engine]]
/// Evaluates a flag in `environment`.
pub(crate) fn evaluate(params: &Params<'_>, environment: &str) -> Result<Resolved, Invalid> {
    // `reuse` chains are followed in a loop; the visited list stops cycles.
    let mut environment = environment;
    let mut visited: Vec<&str> = Vec::new();
    loop {
        let Some(config) = params.def.environments.get(environment) else {
            return Ok(Resolved::Error(format!(
                "Could not find envConfig for \"{environment}\""
            )));
        };
        let config = config
            .as_ref()
            .map_err(|message| Invalid(message.clone()))?;
        let EnvConfig::Reuse(target) = config else {
            return evaluate_config(params, config);
        };
        if !params.def.environments.contains_key(target) {
            return Err(Invalid(format!(
                "Could not find envConfig for \"{target}\" when reusing"
            )));
        }
        if visited.contains(&target.as_str()) {
            return Ok(Resolved::Error(format!(
                "Circular environment reuse detected: \"{target}\""
            )));
        }
        visited.push(environment);
        environment = target;
    }
}

fn evaluate_config(params: &Params<'_>, config: &EnvConfig) -> Result<Resolved, Invalid> {
    match config {
        EnvConfig::Paused(outcome) => resolve(params, outcome, Reason::Paused),
        // Followed by `evaluate` before getting here.
        EnvConfig::Reuse(target) => {
            Ok(Resolved::Error(format!("unresolved reuse of \"{target}\"")))
        }
        EnvConfig::Active {
            targets,
            rules,
            fallthrough,
        } => {
            for (index, list) in targets.iter().enumerate() {
                if match_target_list(list, params)? {
                    return resolve(params, &Outcome::Variant(index as f64), Reason::TargetMatch);
                }
            }
            for rule in rules {
                let rule = rule.as_ref().map_err(|message| Invalid(message.clone()))?;
                if match_conditions(&rule.conditions, params, 0)? {
                    return resolve(params, &rule.outcome, Reason::RuleMatch);
                }
            }
            resolve(params, fallthrough, Reason::Fallthrough)
        }
    }
}

fn resolve(params: &Params<'_>, outcome: &Outcome, reason: Reason) -> Result<Resolved, Invalid> {
    let index = resolve_outcome(params, outcome)?;
    Ok(Resolved::Variant { index, reason })
}

/// The variant index an outcome selects.
fn resolve_outcome(params: &Params<'_>, outcome: &Outcome) -> Result<usize, Invalid> {
    let def = params.def;
    match outcome {
        Outcome::Variant(index) => variant(def, *index),
        Outcome::Split {
            base,
            weights,
            default,
        } => weighted_index(params, base, weights, *default, def.seed),
        Outcome::Experiment => {
            let Some(experiment) = &def.experiment else {
                return Err(Invalid("Experiment not found".to_owned()));
            };
            let default = variant(def, experiment.default)?;
            let unit = access(&experiment.base, params.entities)?;
            let Some(Value::String(unit)) = unit.as_deref() else {
                return Ok(default);
            };
            let ramp = experiment.ramp_percentage.unwrap_or(100.0);
            let enrolled = ramp >= 100.0
                || (ramp > 0.0
                    && f64::from(hash(unit, experiment.enrollment_seed)) < boundary(ramp, 100.0));
            if !enrolled {
                return Ok(default);
            }
            weighted_index(
                params,
                &experiment.base,
                &experiment.weights,
                experiment.default,
                def.seed,
            )
        }
        Outcome::Rollout {
            base,
            start,
            from,
            to,
            default,
            slots,
            final_promille,
        } => {
            let lhs = access(base, params.entities)?;
            let default = variant(def, *default)?;
            let Some(Value::String(lhs)) = lhs.as_deref() else {
                return Ok(default);
            };
            let elapsed = params.now_ms - start;
            let roll_from = variant(def, *from)?;
            if elapsed < 0.0 || slots.is_empty() {
                return Ok(roll_from);
            }
            // Each slot is served for its duration; after the last one,
            // `finalPromille` (everyone, by default).
            let mut cumulative = 0.0;
            let mut current = 0.0;
            let mut exhausted = true;
            for (promille, duration) in slots {
                current = *promille;
                cumulative += duration;
                if cumulative > elapsed {
                    exhausted = false;
                    break;
                }
            }
            if exhausted {
                current = final_promille.unwrap_or(PROMILLE_SCALE);
            }
            if current <= 0.0 {
                return Ok(roll_from);
            }
            let roll_to = variant(def, *to)?;
            if current >= PROMILLE_SCALE {
                return Ok(roll_to);
            }
            let bucket = f64::from(hash(lhs, def.seed));
            // The lower-index variant takes the low buckets, exactly as the
            // equivalent split does, so switching between them reassigns no one.
            if to < from {
                Ok(if bucket < boundary(current, PROMILLE_SCALE) {
                    roll_to
                } else {
                    roll_from
                })
            } else {
                Ok(
                    if bucket < boundary(PROMILLE_SCALE - current, PROMILLE_SCALE) {
                        roll_from
                    } else {
                        roll_to
                    },
                )
            }
        }
        Outcome::Unknown(kind) => Err(Invalid(format!("unknown outcome type \"{kind}\""))),
    }
}

/// Checks a variant index (`getVariant`).
fn variant(def: &FlagDef, index: f64) -> Result<usize, Invalid> {
    let len = def.variants.len();
    if index < 0.0 || index >= len as f64 || index.fract() != 0.0 {
        return Err(Invalid(format!(
            "Invalid variant index {}, variants length is {len}",
            js::number_to_string(index)
        )));
    }
    Ok(index as usize)
}

fn weighted_index(
    params: &Params<'_>,
    base: &Path,
    weights: &[f64],
    default: f64,
    seed: f64,
) -> Result<usize, Invalid> {
    let lhs = access(base, params.entities)?;
    let Some(Value::String(lhs)) = lhs.as_deref() else {
        return variant(params.def, default);
    };
    let bucket = f64::from(hash(lhs, seed));
    let total: f64 = weights.iter().sum();
    let mut cumulative = 0.0;
    for (index, weight) in weights.iter().enumerate() {
        cumulative += weight;
        // With a zero total every boundary is NaN and nothing matches.
        if bucket < boundary(cumulative, total) {
            return variant(params.def, index as f64);
        }
    }
    variant(params.def, default)
}

/// `Math.floor((numerator / denominator) * 2^32)`: a hash is below the
/// fraction iff `hash < boundary`.
fn boundary(numerator: f64, denominator: f64) -> f64 {
    ((numerator / denominator) * HASH_SPACE).floor()
}

/// xxHash32 of the UTF-8 bytes, seeded with `ToUint32(seed)`.
pub(crate) fn hash(input: &str, seed: f64) -> u32 {
    xxhash_rust::xxh32::xxh32(input.as_bytes(), to_uint32(seed))
}

fn to_uint32(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(HASH_SPACE) as u32
}

/// Reads `path` from the entities like `getProperty` (`key in acc`).
fn access<'a>(path: &Path, entities: &'a Value) -> Result<JsValue<'a>, Invalid> {
    let mut acc: JsValue<'a> = Some(Cow::Borrowed(entities));
    for key in path {
        let Some(current) = acc else {
            return Ok(None);
        };
        if !js::truthy(&current) {
            acc = None;
            continue;
        }
        acc = match current {
            Cow::Borrowed(Value::Object(map)) => {
                map.get(key_string(key).as_ref()).map(Cow::Borrowed)
            }
            Cow::Owned(Value::Object(map)) => {
                map.get(key_string(key).as_ref()).cloned().map(Cow::Owned)
            }
            Cow::Borrowed(Value::Array(items)) => array_key(items, key).map(|v| match v {
                ArrayKey::Item(i) => Cow::Borrowed(&items[i]),
                ArrayKey::Length => Cow::Owned(Value::from(items.len())),
            }),
            Cow::Owned(Value::Array(items)) => array_key(&items, key).map(|v| match v {
                ArrayKey::Item(i) => Cow::Owned(items[i].clone()),
                ArrayKey::Length => Cow::Owned(Value::from(items.len())),
            }),
            // `key in "abc"` throws a TypeError in JavaScript.
            _ => {
                return Err(Invalid(
                    "Cannot use 'in' operator to search for a key in a non-object entity"
                        .to_owned(),
                ));
            }
        };
    }
    Ok(acc)
}

enum ArrayKey {
    Item(usize),
    Length,
}

fn key_string(key: &PathKey) -> Cow<'_, str> {
    match key {
        PathKey::Str(s) => Cow::Borrowed(s),
        PathKey::Num(n) => Cow::Owned(js::number_to_string(*n)),
    }
}

fn array_key(items: &[Value], key: &PathKey) -> Option<ArrayKey> {
    let key = key_string(key);
    if key == "length" {
        return Some(ArrayKey::Length);
    }
    // Canonical array indices only ("1", not "01" or "1.0").
    let index: usize = key.parse().ok()?;
    (index.to_string() == key && index < items.len()).then_some(ArrayKey::Item(index))
}

fn match_target_list(list: &TargetList, params: &Params<'_>) -> Result<bool, Invalid> {
    for (kind, attributes) in list {
        for (attribute, values) in attributes {
            let path = vec![PathKey::Str(kind.clone()), PathKey::Str(attribute.clone())];
            if let Some(Value::String(entity)) = access(&path, params.entities)?.as_deref()
                && values.iter().any(|v| v == entity)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn match_conditions(
    conditions: &[Condition],
    params: &Params<'_>,
    depth: usize,
) -> Result<bool, Invalid> {
    for condition in conditions {
        if !match_condition(condition, params, depth)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn match_condition(
    condition: &Condition,
    params: &Params<'_>,
    depth: usize,
) -> Result<bool, Invalid> {
    let path = match &condition.lhs {
        // `rawRhs && matchSegmentCondition(..)`: a falsy rhs never matches.
        Lhs::Segment => {
            return match &condition.rhs {
                Some(rhs) if js::truthy(rhs) => {
                    match_segment_condition(condition.cmp, rhs, params, depth)
                }
                _ => Ok(false),
            };
        }
        Lhs::Entity(path) => path,
    };
    let ignore_case = condition.ignore_case && condition.cmp.ignores_case();
    let mut lhs = access(path, params.entities)?;
    let mut rhs = condition.rhs.as_ref().map(Cow::Borrowed);
    if ignore_case {
        lhs = js::lower(lhs);
        rhs = js::lower(rhs);
    }
    Ok(compare(condition, lhs.as_deref(), rhs.as_deref()))
}

/// One comparator; never fails (the TypeScript engine catches errors here).
fn compare(condition: &Condition, lhs: Option<&Value>, rhs: Option<&Value>) -> bool {
    let str_pair = || match (lhs, rhs) {
        (Some(Value::String(l)), Some(Value::String(r))) => Some((l.as_str(), r.as_str())),
        _ => None,
    };
    fn array(v: Option<&Value>) -> Option<&[Value]> {
        match v {
            Some(Value::Array(items)) => Some(items.as_slice()),
            _ => None,
        }
    }
    let defined = |v: Option<&Value>| v.is_some_and(|v| !v.is_null());
    let relational = |accept: fn(Ordering) -> bool| {
        let (Some(l), Some(r)) = (lhs, rhs) else {
            return false;
        };
        if l.is_null() || !matches!(r, Value::Number(_) | Value::String(_)) {
            return false;
        }
        js::compare(l, r).is_some_and(accept)
    };
    let regex = || match (lhs, &condition.regex) {
        (Some(Value::String(l)), Some(re)) if js::utf16_len(l) <= MAX_REGEX_INPUT_LENGTH => {
            Some(re.test(l))
        }
        _ => None,
    };
    let date = |accept: fn(Ordering) -> bool| match str_pair() {
        Some((l, r)) => match (js::parse_date(l), js::parse_date(r)) {
            (Some(a), Some(b)) => a.partial_cmp(&b).is_some_and(accept),
            _ => false,
        },
        None => false,
    };
    match condition.cmp {
        Comparator::Eq => js::strict_eq(lhs, rhs),
        Comparator::NotEq => !js::strict_eq(lhs, rhs),
        Comparator::OneOf => array(rhs).is_some_and(|r| js::includes(r, lhs)),
        Comparator::NotOneOf => array(rhs).is_some_and(|r| lhs.is_some() && !js::includes(r, lhs)),
        Comparator::ContainsAllOf => match (array(lhs), array(rhs)) {
            (Some(l), Some(r)) => {
                // `new Set(lhs.filter(isString)).size === lhs.length`: only
                // unique strings take this path, which ignores non-string
                // items on the right.
                if all_unique_strings(l) {
                    r.iter()
                        .filter(|item| item.is_string())
                        .all(|item| l.contains(item))
                } else {
                    r.iter().all(|item| js::includes(l, Some(item)))
                }
            }
            _ => false,
        },
        Comparator::ContainsAnyOf => match (array(lhs), array(rhs)) {
            (Some(l), Some(r)) => {
                if r.iter().all(Value::is_string) {
                    l.iter().any(|item| item.is_string() && r.contains(item))
                } else {
                    l.iter().any(|item| js::includes(r, Some(item)))
                }
            }
            _ => false,
        },
        Comparator::ContainsNoneOf => match (array(lhs), array(rhs)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(l), Some(r)) => {
                if r.iter().all(Value::is_string) {
                    l.iter().all(|item| !(item.is_string() && r.contains(item)))
                } else {
                    l.iter().all(|item| !js::includes(r, Some(item)))
                }
            }
        },
        Comparator::StartsWith => str_pair().is_some_and(|(l, r)| l.starts_with(r)),
        Comparator::NotStartsWith => str_pair().is_some_and(|(l, r)| !l.starts_with(r)),
        Comparator::EndsWith => str_pair().is_some_and(|(l, r)| l.ends_with(r)),
        Comparator::NotEndsWith => str_pair().is_some_and(|(l, r)| !l.ends_with(r)),
        Comparator::Contains => str_pair().is_some_and(|(l, r)| l.contains(r)),
        Comparator::NotContains => str_pair().is_some_and(|(l, r)| !l.contains(r)),
        Comparator::Exists => defined(lhs),
        Comparator::NotExists => !defined(lhs),
        Comparator::Gt => relational(Ordering::is_gt),
        Comparator::Gte => relational(Ordering::is_ge),
        Comparator::Lt => relational(Ordering::is_lt),
        Comparator::Lte => relational(Ordering::is_le),
        Comparator::Regex => regex() == Some(true),
        Comparator::NotRegex => regex() == Some(false),
        Comparator::Before => date(Ordering::is_lt),
        Comparator::After => date(Ordering::is_gt),
        Comparator::Unknown => false,
    }
}

fn all_unique_strings(items: &[Value]) -> bool {
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .all(|item| item.as_str().is_some_and(|s| seen.insert(s)))
}

fn match_segment_condition(
    cmp: Comparator,
    rhs: &Value,
    params: &Params<'_>,
    depth: usize,
) -> Result<bool, Invalid> {
    let lookup = |id: &Value| -> Option<&SegmentEntry> {
        let id = match id {
            Value::String(s) => Cow::Borrowed(s.as_str()),
            other => Cow::Owned(js::to_js_string(other)),
        };
        params.segments.get(id.as_ref())
    };
    let matches = |id: &Value| -> Result<Option<bool>, Invalid> {
        match lookup(id) {
            None => Ok(None),
            Some(Err(message)) => Err(Invalid(format!("invalid segment: {message}"))),
            Some(Ok(segment)) => match_segment(segment, params, depth + 1).map(Some),
        }
    };
    match cmp {
        Comparator::Eq => Ok(matches(rhs)?.unwrap_or(false)),
        Comparator::NotEq => Ok(matches(rhs)?.is_some_and(|m| !m)),
        Comparator::OneOf => match rhs {
            Value::Array(ids) => {
                for id in ids {
                    if matches(id)? == Some(true) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        },
        Comparator::NotOneOf => match rhs {
            Value::Array(ids) => {
                for id in ids {
                    if matches(id)?.is_none_or(|m| m) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Err(Invalid("`!oneOf` on segments needs an array".to_owned())),
        },
        other => Err(Invalid(format!(
            "Comparator {other:?} not implemented for segment"
        ))),
    }
}

fn match_segment(segment: &Segment, params: &Params<'_>, depth: usize) -> Result<bool, Invalid> {
    if depth > MAX_SEGMENT_DEPTH {
        return Err(Invalid(
            "segments nest too deeply (or reference each other)".to_owned(),
        ));
    }
    if let Some(include) = &segment.include
        && match_target_list(include, params)?
    {
        return Ok(true);
    }
    if let Some(exclude) = &segment.exclude
        && match_target_list(exclude, params)?
    {
        return Ok(false);
    }
    for rule in &segment.rules {
        if match_conditions(&rule.conditions, params, depth)? {
            return match &rule.outcome {
                SegmentOutcome::All => Ok(true),
                SegmentOutcome::Split {
                    base,
                    pass_promille,
                } => {
                    let lhs = access(base, params.entities)?;
                    let Some(Value::String(lhs)) = lhs.as_deref() else {
                        return Ok(false);
                    };
                    if *pass_promille <= 0.0 {
                        return Ok(false);
                    }
                    if *pass_promille >= PROMILLE_SCALE {
                        return Ok(true);
                    }
                    Ok(f64::from(hash(lhs, params.def.seed))
                        < boundary(*pass_promille, PROMILLE_SCALE))
                }
                SegmentOutcome::Unknown(kind) => {
                    Err(Invalid(format!("unknown segment outcome {kind}")))
                }
            };
        }
    }
    Ok(false)
}
