//! Engine tests: expected values are those `@vercel/flags-core` states in its
//! own tests (seeds, ids and resulting counts), so buckets match bit for bit.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::{Datafile, EvaluationError, Reason};

/// A one-flag datafile in `production`.
fn datafile(flag: Value) -> Datafile {
    datafile_with_segments(flag, json!({}))
}

fn datafile_with_segments(flag: Value, segments: Value) -> Datafile {
    Datafile::from_value(json!({
        "projectId": "prj_test",
        "environment": "production",
        "definitions": { "flag": flag },
        "segments": segments,
    }))
    .unwrap()
}

fn value(datafile: &Datafile, entities: Value) -> Value {
    datafile
        .evaluate("flag", Value::Null, &entities)
        .into_value()
}

fn split(weights: Value, seed: u32, variants: Value) -> Datafile {
    datafile(json!({
        "seed": seed,
        "variants": variants,
        "environments": { "production": { "fallthrough": {
            "type": "split", "base": ["user", "id"], "defaultVariant": 0, "weights": weights
        }}}
    }))
}

// @lat: [[tests#vercel-flags-core#Buckets match the TypeScript engine]]
#[test]
fn buckets_match_the_typescript_engine() {
    // Reference xxHash32 values.
    assert_eq!(super::eval::hash("", 0.0), 0x02CC_5D05);
    assert_eq!(super::eval::hash("abc", 0.0), 0x32D1_53FF);

    // `@vercel/flags-core`: 10k ids over four equal weights with seed 9.
    for weights in [json!([1, 1, 1, 1]), json!([1000, 1000, 1000, 1000])] {
        let flag = split(weights, 9, json!(["a", "b", "c", "d"]));
        let mut totals = [0; 4];
        for i in 0..10_000 {
            let v = value(&flag, json!({ "user": { "id": format!("uid{i}") } }));
            totals[["a", "b", "c", "d"].iter().position(|x| v == *x).unwrap()] += 1;
        }
        assert_eq!(totals, [2477, 2602, 2458, 2463]);
    }

    // Single ids, from the same suite.
    let uid1 = json!({ "user": { "id": "uid1" } });
    assert_eq!(
        value(
            &split(json!([5000, 5000]), 7, json!([false, true])),
            uid1.clone()
        ),
        json!(false)
    );
    assert_eq!(
        value(
            &split(json!([5000, 5000]), 9, json!([false, true])),
            uid1.clone()
        ),
        json!(true)
    );
    let many = json!(
        "abcdefghijlmn"
            .chars()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    let mut weights = vec![0; 13];
    weights[12] = 10_000;
    assert_eq!(
        value(&split(json!(weights), 7, many.clone()), uid1.clone()),
        json!("n")
    );
    let mut weights = vec![0; 13];
    weights[9] = 10_000;
    assert_eq!(value(&split(json!(weights), 7, many), uid1), json!("j"));
    // No entity: the default variant.
    assert_eq!(
        value(
            &split(json!([0, 10_000]), 7, json!([false, true])),
            json!({})
        ),
        json!(false)
    );
}

// @lat: [[tests#vercel-flags-core#Segment splits match the TypeScript engine]]
#[test]
fn segment_splits_match_the_typescript_engine() {
    for (promille, expected) in [(50_000, 5023), (1_000, 118), (99_000, 9903)] {
        let mut passed = 0;
        for i in 0..10_000 {
            let name = format!("name{i}");
            let flag = datafile_with_segments(
                json!({
                    "variants": [false, true],
                    "environments": { "production": {
                        "rules": [{ "conditions": [["segment", "oneOf", ["segment1"]]], "outcome": 1 }],
                        "fallthrough": 0
                    }}
                }),
                json!({ "segment1": { "rules": [{
                    "conditions": [[["user", "name"], "eq", name]],
                    "outcome": { "type": "split", "base": ["user", "name"], "passPromille": promille }
                }]}}),
            );
            if value(&flag, json!({ "user": { "name": name } })) == json!(true) {
                passed += 1;
            }
        }
        assert_eq!(passed, expected, "passPromille {promille}");
    }
}

const HOUR_MS: u64 = 3_600_000;
const START_MS: u64 = 1_000_000_000_000;

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn rollout(from: u32, to: u32, slots: Value) -> Datafile {
    datafile(json!({
        "seed": 7,
        "variants": [false, true],
        "environments": { "production": { "fallthrough": {
            "type": "rollout", "base": ["user", "id"], "startTimestamp": START_MS,
            "rollFromVariant": from, "rollToVariant": to, "defaultVariant": from, "slots": slots
        }}}
    }))
}

// @lat: [[tests#vercel-flags-core#Rollouts follow their slots and equal splits]]
#[test]
fn rollouts_follow_their_slots_and_equal_splits() {
    let uid = |i: u32| json!({ "user": { "id": format!("uid{i}") } });
    let staged = rollout(0, 1, json!([[0, 6 * HOUR_MS], [50_000, 6 * HOUR_MS]]));
    let eval_at = |flag: &Datafile, i, ms| flag.evaluate_at("flag", false, &uid(i), at(ms));
    // Before the start: everyone on the old variant.
    let before = eval_at(&staged, 1, START_MS - 1);
    assert!(!before.value());
    assert_eq!(before.reason(), Reason::Fallthrough);
    // After every slot: everyone on the new variant.
    let after = (0..1000).filter(|i| *eval_at(&staged, *i, START_MS + 13 * HOUR_MS).value());
    assert_eq!(after.count(), 1000);

    // A rollout at p equals the split {rollFrom: 100000 - p, rollTo: p}.
    for (from, to) in [(0, 1), (1, 0)] {
        for promille in [1_000, 30_000, 50_000, 70_000, 99_000] {
            let flag = rollout(from, to, json!([[promille, 100 * HOUR_MS]]));
            let mut weights = [0; 2];
            weights[from as usize] = 100_000 - promille;
            weights[to as usize] = promille;
            let equal = datafile(json!({
                "seed": 7,
                "variants": [false, true],
                "environments": { "production": { "fallthrough": {
                    "type": "split", "base": ["user", "id"], "defaultVariant": from, "weights": weights
                }}}
            }));
            for i in 0..1000 {
                assert_eq!(
                    eval_at(&flag, i, START_MS).value(),
                    eval_at(&equal, i, START_MS).value(),
                    "uid{i} at {promille} ({from}→{to})"
                );
            }
        }
    }
}

fn condition(cond: Value, entities: Value) -> bool {
    let flag = datafile(json!({
        "variants": [false, true],
        "environments": { "production": {
            "rules": [{ "conditions": [cond], "outcome": 1 }],
            "fallthrough": 0
        }}
    }));
    value(&flag, entities) == json!(true)
}

// @lat: [[tests#vercel-flags-core#Comparators follow JavaScript semantics]]
#[test]
fn comparators_follow_javascript_semantics() {
    let user = |v: Value| json!({ "user": { "id": v } });
    let id = json!(["user", "id"]);
    let cases: &[(Value, Value, bool)] = &[
        (json!([id, "eq", "uid1"]), user(json!("uid1")), true),
        (json!([id, "eq", "uid2"]), user(json!("uid1")), false),
        (json!([id, "eq", "uid1"]), json!({}), false),
        (json!([id, "!eq", "uid1"]), json!({}), true),
        (json!([id, "eq", "UID1", "i"]), user(json!("uid1")), true),
        (
            json!([id, "eq", "UID1", { "i": true }]),
            user(json!("uid1")),
            true,
        ),
        (json!([id, "eq", 1, "i"]), user(json!(1)), true),
        (json!([id, "oneOf", ["a", "b"]]), user(json!("b")), true),
        (json!([id, "!oneOf", ["a", "b"]]), json!({}), false),
        (json!([id, "!oneOf", ["a", "b"]]), user(json!("c")), true),
        (
            json!([id, "containsAllOf", ["a", "b"]]),
            user(json!(["a", "b", "c"])),
            true,
        ),
        (
            json!([id, "containsAllOf", ["a", "x"]]),
            user(json!(["a", "b"])),
            false,
        ),
        // Unique strings ignore non-string items on the right; duplicates do not.
        (
            json!([id, "containsAllOf", ["a", 1]]),
            user(json!(["a"])),
            true,
        ),
        (
            json!([id, "containsAllOf", ["a", 1]]),
            user(json!(["a", "a"])),
            false,
        ),
        (
            json!([id, "containsAnyOf", ["x", "b"]]),
            user(json!(["a", "b"])),
            true,
        ),
        (
            json!([id, "containsNoneOf", ["x"]]),
            user(json!("not an array")),
            true,
        ),
        (
            json!([id, "containsNoneOf", ["a"]]),
            user(json!(["a"])),
            false,
        ),
        (json!([id, "startsWith", "ab"]), user(json!("abc")), true),
        (json!([id, "!startsWith", "ab"]), json!({}), false),
        (json!([id, "endsWith", "BC", "i"]), user(json!("abc")), true),
        (json!([id, "contains", "b"]), user(json!("abc")), true),
        (json!([id, "!contains", "x"]), user(json!("abc")), true),
        (json!([id, "ex"]), user(json!(0)), true),
        (json!([id, "ex"]), user(json!(null)), false),
        (json!([id, "!ex"]), json!({}), true),
        (json!([id, "gt", 5]), user(json!(6)), true),
        (json!([id, "gt", 5]), json!({}), false),
        (json!([id, "gte", 5]), user(json!(5)), true),
        (json!([id, "lt", 5]), user(json!(4)), true),
        (json!([id, "lte", 5]), user(json!(6)), false),
        // Timestamps are epoch milliseconds compared with gt/lt.
        (
            json!([id, "gt", 1_700_000_000_000_u64]),
            user(json!(1_800_000_000_000_u64)),
            true,
        ),
        // JavaScript coercion: "10" > 9, and strings compare by code units.
        (json!([id, "gt", 9]), user(json!("10")), true),
        (json!([id, "gt", "9"]), user(json!("10")), false),
        (
            json!([id, "regex", { "type": "regex", "pattern": "^u\\d$", "flags": "" }]),
            user(json!("u1")),
            true,
        ),
        (
            json!([id, "regex", { "type": "regex", "pattern": "^U", "flags": "i" }]),
            user(json!("u1")),
            true,
        ),
        (
            json!([id, "!regex", { "type": "regex", "pattern": "^u", "flags": "" }]),
            user(json!("x")),
            true,
        ),
        (
            json!([id, "!regex", { "type": "regex", "pattern": "^u", "flags": "" }]),
            json!({}),
            false,
        ),
        (
            json!([id, "before", "2025-01-01T00:00:00.000Z"]),
            user(json!("2024-06-01")),
            true,
        ),
        (
            json!([id, "after", "2025-01-01T00:00:00.000Z"]),
            user(json!("2024-06-01")),
            false,
        ),
        (
            json!([id, "after", "2025-01-01"]),
            user(json!("not a date")),
            false,
        ),
        // A comparator this version does not know never matches.
        (
            json!([id, "someFutureComparator", "x"]),
            user(json!("x")),
            false,
        ),
    ];
    for (cond, entities, expected) in cases {
        assert_eq!(
            condition(cond.clone(), entities.clone()),
            *expected,
            "{cond} with {entities}"
        );
    }
    // Inputs over 10 000 UTF-16 code units never match a regex.
    let regex = json!([id, "regex", { "type": "regex", "pattern": "a", "flags": "" }]);
    assert!(condition(regex.clone(), user(json!("a".repeat(10_000)))));
    assert!(!condition(regex, user(json!("a".repeat(10_001)))));
    // Expected values from Node: `new RegExp(pattern, flags).test(text)`.
    let regex_cases: &[(&str, &str, &str, bool)] = &[
        // Without `u` the pattern is UTF-16 too: an astral character is two
        // units, and `.` matches one of them.
        ("🎉", "", "party 🎉", true),
        ("^.$", "", "🎉", false),
        ("^..$", "", "🎉", true),
        ("^.$", "u", "🎉", true),
        // `g`/`y` are stripped before the flags are checked, as in TS.
        ("a", "gg", "a", true),
        ("A", "gig", "a", true),
        ("a", "ii", "a", false),
        ("a", "x", "a", false),
        ("(", "", "(", false),
        // Lookbehind and backreferences (the `regex` crate has neither).
        (r"(?<=@)example\.com$", "", "a@example.com", true),
        (r"^(\w)\1$", "", "aa", true),
    ];
    for (pattern, flags, text, expected) in regex_cases {
        let cond = json!([id, "regex", { "type": "regex", "pattern": pattern, "flags": flags }]);
        assert_eq!(
            condition(cond, user(json!(text))),
            *expected,
            "/{pattern}/{flags} on {text:?}"
        );
    }
}

// @lat: [[tests#vercel-flags-core#Evaluation order follows the TypeScript engine]]
#[test]
fn evaluation_order_follows_the_typescript_engine() {
    let flag = datafile(json!({
        "variants": ["off", "target", "rule", "fall"],
        "variantIds": ["v-off", "v-target", "v-rule", "v-fall"],
        "environments": {
            "production": {
                "targets": [{}, { "user": { "id": ["vip"] } }],
                "rules": [{ "conditions": [[["user", "plan"], "eq", "pro"]], "outcome": 2 }],
                "fallthrough": 3
            },
            "preview": 0
        }
    }));
    let eval = |entities: Value| flag.evaluate("flag", String::new(), &entities);
    let target = eval(json!({ "user": { "id": "vip", "plan": "pro" } }));
    assert_eq!(
        (target.value().as_str(), target.reason()),
        ("target", Reason::TargetMatch)
    );
    assert_eq!(target.variant_id(), Some("v-target"));
    let rule = eval(json!({ "user": { "id": "x", "plan": "pro" } }));
    assert_eq!(
        (rule.value().as_str(), rule.reason()),
        ("rule", Reason::RuleMatch)
    );
    let fall = eval(json!({}));
    assert_eq!(
        (fall.value().as_str(), fall.reason()),
        ("fall", Reason::Fallthrough)
    );

    // A paused environment, and reuse of it.
    let paused = datafile(json!({
        "variants": [false, true],
        "environments": { "production": { "reuse": "preview" }, "preview": 1 }
    }));
    let result = paused.evaluate("flag", false, &json!({}));
    assert_eq!((*result.value(), result.reason()), (true, Reason::Paused));
}

// @lat: [[tests#vercel-flags-core#Failed evaluations serve the default]]
#[test]
fn failed_evaluations_serve_the_default() {
    let flag = datafile(json!({ "variants": [1, 2], "environments": { "production": 1 } }));
    let missing = flag.evaluate("nope", 7, &json!({}));
    assert_eq!((*missing.value(), missing.reason()), (7, Reason::Error));
    assert_eq!(missing.error(), Some(&EvaluationError::FlagNotFound));
    let mismatch = flag.evaluate("flag", "default".to_owned(), &json!({}));
    assert_eq!(mismatch.value(), "default");
    assert!(matches!(
        mismatch.error(),
        Some(EvaluationError::TypeMismatch(_))
    ));

    let cases = [
        // No config for this environment.
        json!({ "variants": [1, 2], "environments": { "preview": 1 } }),
        // Circular reuse.
        json!({ "variants": [1, 2], "environments": { "production": { "reuse": "a" }, "a": { "reuse": "production" } } }),
        // Variant index out of range.
        json!({ "variants": [1, 2], "environments": { "production": 5 } }),
        // An outcome type this version does not know.
        json!({ "variants": [1, 2], "environments": { "production": { "fallthrough": { "type": "future" } } } }),
        // A malformed definition does not fail the datafile.
        json!({ "variants": "nope" }),
    ];
    for def in cases {
        let result = datafile(def.clone()).evaluate("flag", 0, &json!({}));
        assert_eq!(
            (*result.value(), result.reason()),
            (0, Reason::Error),
            "{def}"
        );
        assert!(
            matches!(result.error(), Some(EvaluationError::InvalidDefinition(_))),
            "{def}"
        );
    }

    // `key in "text"` throws in JavaScript: an error result, not a panic.
    let deep = datafile(json!({
        "variants": [false, true],
        "environments": { "production": {
            "rules": [{ "conditions": [[["user", "id", "x"], "eq", "a"]], "outcome": 1 }],
            "fallthrough": 0
        }}
    }));
    assert_eq!(
        deep.evaluate("flag", false, &json!({ "user": { "id": "text" } }))
            .reason(),
        Reason::Error
    );
}

#[test]
fn experiments_enrol_by_ramp() {
    let experiment = |ramp: f64| {
        datafile(json!({
            "seed": 7,
            "variants": ["control", "treatment"],
            "experiment": {
                "id": "exp", "base": ["user", "id"], "weights": [0, 1],
                "defaultVariant": 0, "enrollmentSeed": 3, "rampPercentage": ramp
            },
            "environments": { "production": { "fallthrough": { "type": "experiment" } } }
        }))
    };
    let uid = json!({ "user": { "id": "uid1" } });
    assert_eq!(value(&experiment(100.0), uid.clone()), json!("treatment"));
    assert_eq!(value(&experiment(0.0), uid.clone()), json!("control"));
    assert_eq!(value(&experiment(100.0), json!({})), json!("control"));
}

#[test]
fn accepts_the_cli_wrapper_and_rejects_bad_envelopes() {
    let wrapped = Datafile::from_json(
        br#"{"datafile":{"projectId":"p","environment":"production","definitions":{},"configUpdatedAt":"1700000000000","revision":4}}"#,
    )
    .unwrap();
    assert_eq!(wrapped.project_id(), "p");
    assert_eq!(wrapped.revision(), Some(4));
    assert_eq!(wrapped.config_updated_at(), Some(1_700_000_000_000.0));
    assert!(Datafile::from_json(b"[]").is_err());
    assert!(Datafile::from_json(br#"{"projectId":"p","environment":"e"}"#).is_err());
}
