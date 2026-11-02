//! The Flags SDK against offline Vercel sources and fixed test values.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vercel_flags::core::Datafile;
use vercel_flags::{EvaluationError, Evaluator, Flag, Local, Reason, Source, SourceMarker};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Checkout {
    Classic,
    OnePage,
}

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
const CHECKOUT: Flag<Checkout> = Flag::builder("checkout")
    .description("Checkout flow")
    .options(&[
        (Checkout::Classic, "Classic"),
        (Checkout::OnePage, "One page"),
    ])
    .default_value(Checkout::Classic);
const MAX_ITEMS: Flag<u32> = Flag::new("max-items", 10);
const MISSING: Flag<u32> = Flag::new("missing", 3);

struct Marketing;
impl SourceMarker for Marketing {}
const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);

#[derive(Deserialize)]
struct Entities {
    user: User,
}
#[derive(Deserialize)]
struct User {
    email: String,
}
const NEW_NAV: Flag<bool, Local<Entities>> = Flag::builder("new-nav")
    .decide(|e: &Entities| e.user.email.ends_with("@example.com"))
    .default_value(false);

fn datafile(project: &str, definitions: Value) -> Datafile {
    Datafile::from_value(json!({
        "projectId": project,
        "environment": "production",
        "configUpdatedAt": 1,
        "definitions": definitions,
    }))
    .unwrap()
}

fn shop_source() -> Source {
    Source::vercel()
        .sdk_key("vf_server_test")
        .datafile(datafile(
            "prj_shop",
            json!({
                "summer-sale": { "variants": [false, true], "environments": { "production": 1 } },
                "checkout": { "variants": ["classic", "one-page", 42], "environments": { "production": {
                    "rules": [{ "conditions": [[["user", "plan"], "eq", "pro"]], "outcome": 1 }],
                    "fallthrough": 0
                }}},
                "max-items": { "variants": ["not a number"], "environments": { "production": 0 } }
            }),
        ))
        .offline()
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-flags#Const flags read typed values]]
#[tokio::test]
async fn const_flags_read_typed_values() {
    let source = shop_source();
    let flags = source
        .evaluator()
        .entities(&json!({ "user": { "plan": "pro" } }))
        .await;
    assert!(flags.get(&SUMMER_SALE).await);
    assert_eq!(flags.get(&CHECKOUT).await, Checkout::OnePage);
    let (sale, checkout) = flags.get_all((&SUMMER_SALE, &CHECKOUT)).await;
    assert!(sale);
    assert_eq!(checkout, Checkout::OnePage);
    let detail = flags.evaluate(&CHECKOUT).await;
    assert_eq!(detail.reason(), Reason::RuleMatch);

    // Values that do not fit the declared type serve the default.
    let limit = flags.evaluate(&MAX_ITEMS).await;
    assert_eq!(*limit.value(), 10);
    assert!(matches!(
        limit.error(),
        Some(EvaluationError::TypeMismatch(_))
    ));
    let missing = flags.evaluate(&MISSING).await;
    assert_eq!(
        (*missing.value(), missing.error()),
        (3, Some(&EvaluationError::FlagNotFound))
    );

    // Metadata stays with the declaration.
    let definition = CHECKOUT.definition();
    assert_eq!(definition.key, "checkout");
    assert_eq!(definition.description, Some("Checkout flow"));
    assert_eq!(definition.default_value, Some(json!("classic")));
    assert_eq!(definition.options[1], (json!("one-page"), "One page"));
}

// @lat: [[tests#vercel-flags#Sources are typed]]
#[tokio::test]
async fn sources_are_typed() {
    let marketing: Source<Marketing> = Source::vercel()
        .sdk_key("vf_server_test")
        .datafile(datafile(
            "prj_marketing",
            json!({ "hero-banner": { "variants": [false, true], "environments": { "production": 1 } } }),
        ))
        .offline()
        .build()
        .unwrap();
    let flags = marketing.evaluator().await;
    assert!(flags.get(&HERO_BANNER).await);
    // `shop_source().evaluator().await.get(&HERO_BANNER)` does not compile;
    // see the `compile_fail` doctest on `Readable`.
}

// @lat: [[tests#vercel-flags#Local flags decide in code]]
#[tokio::test]
async fn local_flags_decide_in_code() {
    let source = shop_source();
    let employee = source
        .evaluator()
        .entities(&json!({ "user": { "email": "ada@example.com" } }))
        .await;
    let nav = employee.evaluate(&NEW_NAV).await;
    assert_eq!((*nav.value(), nav.reason()), (true, Reason::Decided));
    let other = source
        .evaluator()
        .entities(&json!({ "user": { "email": "bob@example.org" } }))
        .await;
    assert!(!other.get(&NEW_NAV).await);
    // Entities that are not the flag's context serve the default.
    let none = source.evaluator().await;
    let nav = none.evaluate(&NEW_NAV).await;
    assert_eq!((*nav.value(), nav.reason()), (false, Reason::Error));
    // Any source's evaluator reads local flags.
    let marketing = Evaluator::<Marketing>::builder()
        .entities(&json!({ "user": { "email": "ada@example.com" } }))
        .build();
    assert!(marketing.get(&NEW_NAV).await);
}

// @lat: [[tests#vercel-flags#Test evaluators serve fixed values]]
#[tokio::test]
async fn test_evaluators_serve_fixed_values() {
    let flags = Evaluator::builder()
        .value(&SUMMER_SALE, true)
        .value(&CHECKOUT, Checkout::OnePage)
        .value(&NEW_NAV, true)
        .build();
    assert!(flags.get(&SUMMER_SALE).await);
    assert_eq!(flags.get(&CHECKOUT).await, Checkout::OnePage);
    assert_eq!(flags.get(&MAX_ITEMS).await, 10); // unset: the default
    assert!(flags.get(&NEW_NAV).await); // fixed values override `decide`
    flags.flush().await;
    assert!(flags.error().is_none());
}

// @lat: [[tests#vercel-flags#Evaluator futures are Send and static]]
#[tokio::test]
async fn evaluator_futures_are_send_and_static() {
    let source = shop_source();
    let request = source.evaluator().entities(&json!({}));
    drop(source);
    let flags = tokio::spawn(std::future::IntoFuture::into_future(request))
        .await
        .unwrap();
    let read = flags.get(&SUMMER_SALE);
    let flush = flags.flush();
    drop(flags);
    assert!(tokio::spawn(read).await.unwrap());
    tokio::spawn(flush).await.unwrap();
}

#[tokio::test]
async fn unavailable_definitions_serve_defaults() {
    let source = Source::vercel()
        .sdk_key("vf_server_test")
        .offline()
        .build()
        .unwrap();
    let flags = source.evaluator().await;
    assert!(flags.error().is_some());
    let sale = flags.evaluate(&SUMMER_SALE).await;
    assert_eq!((*sale.value(), sale.reason()), (false, Reason::Error));
}
