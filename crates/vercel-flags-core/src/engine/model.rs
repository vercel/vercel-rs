//! The compiled form of a datafile's packed definitions.
//!
//! Each flag and segment is decoded on its own, so one definition this
//! version does not understand (a new outcome type, malformed data) fails
//! only that flag, never the whole datafile. Unknown comparators decode and
//! never match, as in `@vercel/flags-core`.

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::js;

/// A path into the entities, such as `["user", "id"]`.
pub(crate) type Path = Vec<PathKey>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PathKey {
    Str(String),
    Num(f64),
}

/// A flag definition, or why it could not be decoded.
pub(crate) type FlagEntry = Result<FlagDef, String>;
/// A segment, or why it could not be decoded.
pub(crate) type SegmentEntry = Result<Segment, String>;

#[derive(Debug)]
pub(crate) struct FlagDef {
    pub(crate) variants: Vec<Value>,
    pub(crate) variant_ids: Vec<Option<String>>,
    /// The `seed` as a JavaScript number (`undefined` hashes like `0`).
    pub(crate) seed: f64,
    pub(crate) experiment: Option<Experiment>,
    /// Decoded per environment: a malformed environment fails only the
    /// evaluations that reach it, as JavaScript only touches what it reads.
    pub(crate) environments: HashMap<String, Decode<EnvConfig>>,
}

#[derive(Debug)]
pub(crate) enum EnvConfig {
    /// A bare variant index: the flag is paused on that variant.
    Paused(Outcome),
    /// Use another environment's configuration.
    Reuse(String),
    Active {
        /// One target list per variant index.
        targets: Vec<TargetList>,
        /// Decoded per rule: a malformed rule fails only evaluations that
        /// reach it, as JavaScript walks rules in order.
        rules: Vec<Decode<Rule>>,
        fallthrough: Outcome,
    },
}

/// `kind → attribute → values`; any match selects the list.
pub(crate) type TargetList = Vec<(String, Vec<(String, Vec<String>)>)>;

#[derive(Debug)]
pub(crate) struct Rule {
    pub(crate) conditions: Vec<Condition>,
    pub(crate) outcome: Outcome,
}

#[derive(Debug)]
pub(crate) enum Outcome {
    /// A variant index (a JavaScript number; validated when used).
    Variant(f64),
    Split {
        base: Path,
        weights: Vec<f64>,
        default: f64,
    },
    Rollout {
        base: Path,
        start: f64,
        from: f64,
        to: f64,
        default: f64,
        slots: Vec<(f64, f64)>,
        final_promille: Option<f64>,
    },
    Experiment,
    /// An outcome type this version does not know; evaluating it fails.
    Unknown(String),
}

#[derive(Debug)]
pub(crate) struct Experiment {
    pub(crate) base: Path,
    pub(crate) weights: Vec<f64>,
    pub(crate) default: f64,
    pub(crate) enrollment_seed: f64,
    pub(crate) ramp_percentage: Option<f64>,
}

#[derive(Debug)]
pub(crate) struct Condition {
    pub(crate) lhs: Lhs,
    pub(crate) cmp: Comparator,
    /// `None` is JavaScript `undefined` (a two-element condition).
    pub(crate) rhs: Option<Value>,
    pub(crate) ignore_case: bool,
    /// Compiled once for `regex`/`!regex`; `None` if the pattern is invalid,
    /// which never matches (JavaScript throws and the engine catches it).
    pub(crate) regex: Option<CompiledRegex>,
}

#[derive(Debug)]
pub(crate) enum Lhs {
    Segment,
    Entity(Path),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Comparator {
    Eq,
    NotEq,
    OneOf,
    NotOneOf,
    ContainsAllOf,
    ContainsAnyOf,
    ContainsNoneOf,
    StartsWith,
    NotStartsWith,
    EndsWith,
    NotEndsWith,
    Contains,
    NotContains,
    Exists,
    NotExists,
    Gt,
    Gte,
    Lt,
    Lte,
    Regex,
    NotRegex,
    Before,
    After,
    /// A comparator this version does not know: never matches.
    Unknown,
}

impl Comparator {
    fn parse(s: &str) -> Self {
        match s {
            "eq" => Self::Eq,
            "!eq" => Self::NotEq,
            "oneOf" => Self::OneOf,
            "!oneOf" => Self::NotOneOf,
            "containsAllOf" => Self::ContainsAllOf,
            "containsAnyOf" => Self::ContainsAnyOf,
            "containsNoneOf" => Self::ContainsNoneOf,
            "startsWith" => Self::StartsWith,
            "!startsWith" => Self::NotStartsWith,
            "endsWith" => Self::EndsWith,
            "!endsWith" => Self::NotEndsWith,
            "contains" => Self::Contains,
            "!contains" => Self::NotContains,
            "ex" => Self::Exists,
            "!ex" => Self::NotExists,
            "gt" => Self::Gt,
            "gte" => Self::Gte,
            "lt" => Self::Lt,
            "lte" => Self::Lte,
            "regex" => Self::Regex,
            "!regex" => Self::NotRegex,
            "before" => Self::Before,
            "after" => Self::After,
            _ => Self::Unknown,
        }
    }

    /// Comparators that honour the case-insensitive option.
    pub(crate) fn ignores_case(self) -> bool {
        matches!(
            self,
            Self::Eq
                | Self::NotEq
                | Self::OneOf
                | Self::NotOneOf
                | Self::ContainsAllOf
                | Self::ContainsAnyOf
                | Self::ContainsNoneOf
                | Self::StartsWith
                | Self::NotStartsWith
                | Self::EndsWith
                | Self::NotEndsWith
                | Self::Contains
                | Self::NotContains
        )
    }
}

/// A JavaScript regular expression, compiled with `regress`.
#[derive(Debug)]
pub(crate) struct CompiledRegex {
    pub(crate) regex: regress::Regex,
    pub(crate) unicode: bool,
}

impl CompiledRegex {
    /// `new RegExp(pattern, flags.replace(/[gy]/g, ""))`, as
    /// `@vercel/flags-core` builds it, or `None` where JavaScript would throw
    /// (bad syntax, unknown or repeated flags).
    fn compile(pattern: &str, flags: &str) -> Option<Self> {
        let mut kept = String::new();
        for flag in flags.chars().filter(|f| !matches!(f, 'g' | 'y')) {
            if !"dimsuv".contains(flag) || kept.contains(flag) {
                return None;
            }
            kept.push(flag);
        }
        let unicode = kept.contains('u') || kept.contains('v');
        if kept.contains('u') && kept.contains('v') {
            return None;
        }
        // Without `u`, JavaScript reads the pattern as UTF-16 code units too,
        // so a character outside the BMP is a pair of units.
        let regex = if unicode {
            regress::Regex::with_flags(pattern, kept.as_str())
        } else {
            regress::Regex::from_unicode(pattern.encode_utf16().map(u32::from), kept.as_str())
        }
        .ok()?;
        Some(Self { regex, unicode })
    }

    /// `regex.test(text)` on UTF-16, as JavaScript sees the string.
    pub(crate) fn test(&self, text: &str) -> bool {
        // Without `u`, JavaScript matches code units, which differs from
        // matching chars only for characters outside the BMP.
        if self.unicode || text.chars().all(|c| (c as u32) < 0x1_0000) {
            return self.regex.find(text).is_some();
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        self.regex.find_from_ucs2(&units, 0).next().is_some()
    }
}

#[derive(Debug)]
pub(crate) struct Segment {
    pub(crate) include: Option<TargetList>,
    pub(crate) exclude: Option<TargetList>,
    pub(crate) rules: Vec<SegmentRule>,
}

#[derive(Debug)]
pub(crate) struct SegmentRule {
    pub(crate) conditions: Vec<Condition>,
    pub(crate) outcome: SegmentOutcome,
}

#[derive(Debug)]
pub(crate) enum SegmentOutcome {
    All,
    Split { base: Path, pass_promille: f64 },
    Unknown(String),
}

// --- decoding ---------------------------------------------------------------

type Decode<T> = Result<T, String>;

fn number(value: &Value, what: &str) -> Decode<f64> {
    value
        .as_f64()
        .ok_or_else(|| format!("{what} must be a number"))
}

fn object<'a>(value: &'a Value, what: &str) -> Decode<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| format!("{what} must be an object"))
}

fn array<'a>(value: &'a Value, what: &str) -> Decode<&'a Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| format!("{what} must be an array"))
}

fn numbers(value: &Value, what: &str) -> Decode<Vec<f64>> {
    array(value, what)?
        .iter()
        .map(|v| number(v, what))
        .collect()
}

fn path(value: &Value) -> Decode<Path> {
    array(value, "an entity path")?
        .iter()
        .map(|key| match key {
            Value::String(s) => Ok(PathKey::Str(s.clone())),
            Value::Number(n) => Ok(PathKey::Num(n.as_f64().unwrap_or(f64::NAN))),
            _ => Err("entity path keys must be strings or numbers".to_owned()),
        })
        .collect()
}

fn field<'a>(map: &'a Map<String, Value>, key: &str) -> Decode<&'a Value> {
    optional(map, key).ok_or_else(|| format!("missing `{key}`"))
}

/// `map[key]`, with `null` read as absent (JavaScript's `?.` and `??`).
fn optional<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !value.is_null())
}

pub(crate) fn flag(value: &Value) -> FlagEntry {
    let map = object(value, "a flag definition")?;
    let variants = array(field(map, "variants")?, "`variants`")?.clone();
    let variant_ids = match optional(map, "variantIds") {
        Some(ids) => array(ids, "`variantIds`")?
            .iter()
            .map(|id| id.as_str().map(str::to_owned))
            .collect(),
        None => Vec::new(),
    };
    let seed = match optional(map, "seed") {
        None => 0.0,
        Some(seed) => number(seed, "`seed`")?,
    };
    let experiment = optional(map, "experiment").map(experiment).transpose()?;
    let environments = object(field(map, "environments")?, "`environments`")?
        .iter()
        .map(|(name, config)| (name.clone(), env_config(config)))
        .collect();
    Ok(FlagDef {
        variants,
        variant_ids,
        seed,
        experiment,
        environments,
    })
}

fn experiment(value: &Value) -> Decode<Experiment> {
    let map = object(value, "`experiment`")?;
    Ok(Experiment {
        base: path(field(map, "base")?)?,
        weights: numbers(field(map, "weights")?, "experiment `weights`")?,
        default: number(field(map, "defaultVariant")?, "`defaultVariant`")?,
        // A missing seed hashes as 0 in JavaScript.
        enrollment_seed: optional(map, "enrollmentSeed")
            .map(|v| number(v, "`enrollmentSeed`"))
            .transpose()?
            .unwrap_or(0.0),
        ramp_percentage: optional(map, "rampPercentage")
            .map(|v| number(v, "`rampPercentage`"))
            .transpose()?,
    })
}

fn env_config(value: &Value) -> Decode<EnvConfig> {
    if let Some(index) = value.as_f64() {
        return Ok(EnvConfig::Paused(Outcome::Variant(index)));
    }
    let map = object(value, "an environment config")?;
    if let Some(reuse) = optional(map, "reuse") {
        let target = reuse.as_str().ok_or("`reuse` must name an environment")?;
        return Ok(EnvConfig::Reuse(target.to_owned()));
    }
    let targets = match optional(map, "targets") {
        Some(targets) => array(targets, "`targets`")?
            .iter()
            .map(target_list)
            .collect::<Decode<_>>()?,
        None => Vec::new(),
    };
    let rules = match optional(map, "rules") {
        Some(rules) => array(rules, "`rules`")?.iter().map(rule).collect(),
        None => Vec::new(),
    };
    Ok(EnvConfig::Active {
        targets,
        rules,
        fallthrough: outcome(field(map, "fallthrough")?)?,
    })
}

fn target_list(value: &Value) -> Decode<TargetList> {
    object(value, "a target list")?
        .iter()
        .map(|(kind, attributes)| {
            let attributes = object(attributes, "target attributes")?
                .iter()
                .map(|(attribute, values)| {
                    let values = array(values, "target values")?
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    Ok((attribute.clone(), values))
                })
                .collect::<Decode<_>>()?;
            Ok((kind.clone(), attributes))
        })
        .collect()
}

fn rule(value: &Value) -> Decode<Rule> {
    let map = object(value, "a rule")?;
    Ok(Rule {
        conditions: conditions(field(map, "conditions")?)?,
        outcome: outcome(field(map, "outcome")?)?,
    })
}

fn conditions(value: &Value) -> Decode<Vec<Condition>> {
    array(value, "`conditions`")?
        .iter()
        .map(condition)
        .collect()
}

fn condition(value: &Value) -> Decode<Condition> {
    let parts = array(value, "a condition")?;
    let lhs = match parts.first() {
        Some(Value::String(s)) if s == "segment" => Lhs::Segment,
        Some(other) => Lhs::Entity(path(other)?),
        None => return Err("a condition needs a left-hand side".to_owned()),
    };
    let cmp = Comparator::parse(
        parts
            .get(1)
            .and_then(Value::as_str)
            .ok_or("a condition needs a comparator")?,
    );
    let rhs = parts.get(2).cloned();
    let ignore_case = match parts.get(3) {
        Some(Value::String(options)) => options.contains('i'),
        Some(Value::Object(options)) => options.get("i") == Some(&Value::Bool(true)),
        _ => false,
    };
    let regex = match (&cmp, &rhs) {
        (Comparator::Regex | Comparator::NotRegex, Some(Value::Object(re)))
            if re.get("type").and_then(Value::as_str) == Some("regex") =>
        {
            let pattern = re
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let flags = re.get("flags").and_then(Value::as_str).unwrap_or_default();
            CompiledRegex::compile(pattern, flags)
        }
        _ => None,
    };
    Ok(Condition {
        lhs,
        cmp,
        rhs,
        ignore_case,
        regex,
    })
}

fn outcome(value: &Value) -> Decode<Outcome> {
    if let Some(index) = value.as_f64() {
        return Ok(Outcome::Variant(index));
    }
    let map = object(value, "an outcome")?;
    let kind = field(map, "type")?.as_str().unwrap_or_default();
    Ok(match kind {
        "split" => Outcome::Split {
            base: path(field(map, "base")?)?,
            weights: numbers(field(map, "weights")?, "split `weights`")?,
            default: number(field(map, "defaultVariant")?, "`defaultVariant`")?,
        },
        "rollout" => Outcome::Rollout {
            base: path(field(map, "base")?)?,
            start: number(field(map, "startTimestamp")?, "`startTimestamp`")?,
            from: number(field(map, "rollFromVariant")?, "`rollFromVariant`")?,
            to: number(field(map, "rollToVariant")?, "`rollToVariant`")?,
            default: number(field(map, "defaultVariant")?, "`defaultVariant`")?,
            slots: array(field(map, "slots")?, "`slots`")?
                .iter()
                .map(|slot| {
                    let pair = numbers(slot, "a rollout slot")?;
                    match pair.as_slice() {
                        [promille, duration, ..] => Ok((*promille, *duration)),
                        _ => Err("a rollout slot needs a promille and a duration".to_owned()),
                    }
                })
                .collect::<Decode<_>>()?,
            final_promille: map
                .get("finalPromille")
                .filter(|v| !v.is_null())
                .map(|v| number(v, "`finalPromille`"))
                .transpose()?,
        },
        "experiment" => Outcome::Experiment,
        other => Outcome::Unknown(other.to_owned()),
    })
}

pub(crate) fn segment(value: &Value) -> SegmentEntry {
    let map = object(value, "a segment")?;
    let rules = match optional(map, "rules") {
        Some(rules) => array(rules, "segment `rules`")?
            .iter()
            .map(|rule| {
                let rule = object(rule, "a segment rule")?;
                let outcome = match field(rule, "outcome")? {
                    Value::Number(n) if n.as_f64() == Some(1.0) => SegmentOutcome::All,
                    Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("split") => {
                        SegmentOutcome::Split {
                            base: path(field(o, "base")?)?,
                            pass_promille: number(field(o, "passPromille")?, "`passPromille`")?,
                        }
                    }
                    other => SegmentOutcome::Unknown(js::to_js_string(other)),
                };
                Ok(SegmentRule {
                    conditions: conditions(field(rule, "conditions")?)?,
                    outcome,
                })
            })
            .collect::<Decode<_>>()?,
        None => Vec::new(),
    };
    Ok(Segment {
        include: optional(map, "include").map(target_list).transpose()?,
        exclude: optional(map, "exclude").map(target_list).transpose()?,
        rules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_bad_flag_does_not_fail_others() {
        assert!(
            flag(&json!({ "variants": [false, true], "environments": { "production": 1 } }))
                .is_ok()
        );
        assert!(flag(&json!({ "variants": "nope", "environments": {} })).is_err());
    }

    #[test]
    fn a_bad_environment_does_not_fail_the_others() {
        let def = flag(&json!({
            "variants": [false, true],
            "variantIds": null,
            "experiment": null,
            "environments": {
                "production": { "targets": null, "rules": null, "fallthrough": 1 },
                "preview": { "rules": [] }
            }
        }))
        .unwrap();
        assert!(matches!(def.environments.get("production"), Some(Ok(_))));
        assert!(matches!(def.environments.get("preview"), Some(Err(_))));
        // Within an environment, a bad rule fails only when reached.
        let def = flag(&json!({
            "variants": [false, true],
            "environments": { "production": {
                "rules": [{ "conditions": [], "outcome": 1 }, { "conditions": "nope", "outcome": 1 }],
                "fallthrough": 0
            } }
        }))
        .unwrap();
        let Some(Ok(EnvConfig::Active { rules, .. })) = def.environments.get("production") else {
            panic!("expected an active config");
        };
        assert!(rules[0].is_ok() && rules[1].is_err());
    }

    #[test]
    fn unknown_comparators_and_outcomes_decode() {
        let def = flag(&json!({
            "variants": [false, true],
            "environments": {
                "production": {
                    "rules": [{ "conditions": [[["user", "id"], "someNewCmp", "x"]], "outcome": 1 }],
                    "fallthrough": { "type": "futureOutcome" }
                }
            }
        }))
        .unwrap();
        let Some(Ok(EnvConfig::Active {
            rules, fallthrough, ..
        })) = def.environments.get("production")
        else {
            panic!("expected an active config");
        };
        assert_eq!(
            rules[0].as_ref().unwrap().conditions[0].cmp,
            Comparator::Unknown
        );
        assert!(matches!(fallthrough, Outcome::Unknown(kind) if kind == "futureOutcome"));
    }
}
