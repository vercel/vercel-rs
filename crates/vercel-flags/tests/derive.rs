//! `#[derive(FlagSet)]`.
#![cfg(feature = "derive")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::json;
use vercel_flags::core::Datafile;
use vercel_flags::{Evaluator, Flag, FlagSet, Local, Source, SourceMarker};

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
static GREETING: LazyLock<Flag<String>> =
    LazyLock::new(|| Flag::builder("greeting").default_value("hi".to_owned()));

fn tagline() -> Flag<String> {
    Flag::builder("tagline").default_value("fresh".to_owned())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Hero {
    Classic,
    Bold,
}

#[derive(Deserialize)]
struct Ctx {
    staff: bool,
}

fn is_staff(ctx: &Ctx) -> bool {
    ctx.staff
}

const STAFF_TOOLS: Flag<bool, Local<Ctx>> = Flag::builder("staff-tools")
    .decide(is_staff)
    .default_value(false);

#[derive(Debug, PartialEq, FlagSet)]
struct PageFlags {
    #[flag(SUMMER_SALE)]
    summer_sale: bool,
    #[flag(default = 10, description = "Items per page")]
    max_items: u32,
    #[flag(key = "theme", default = "light".to_owned())]
    theme: String,
    #[flag(STAFF_TOOLS)]
    staff_tools: bool,
    #[flag(default = "basic".to_owned())]
    r#type: String,
    #[flag(GREETING)]
    greeting: String,
    #[flag(tagline())]
    tagline: String,
}

struct Marketing;
impl SourceMarker for Marketing {}

#[derive(Debug, PartialEq, FlagSet)]
#[flag_set(source = Marketing)]
struct MarketingFlags {
    #[flag(default = Hero::Classic)]
    hero: Hero,
}

// @lat: [[tests#vercel-flags#Derived flag sets load together]]
#[tokio::test]
async fn derived_flag_sets_load_together() {
    let source = Source::vercel()
        .sdk_key("vf_server_test")
        .datafile(
            Datafile::from_value(json!({
                "projectId": "prj_shop",
                "environment": "production",
                "definitions": {
                    "summer-sale": { "variants": [false, true], "environments": { "production": 1 } },
                    "max-items": { "variants": [25], "environments": { "production": 0 } },
                    "type": { "variants": ["plus"], "environments": { "production": 0 } }
                }
            }))
            .unwrap(),
        )
        .offline()
        .build()
        .unwrap();
    let flags = source.evaluator().entities(&json!({ "staff": true })).await;
    let page: PageFlags = flags.load().await;
    assert_eq!(
        page,
        PageFlags {
            summer_sale: true,
            max_items: 25,
            theme: "light".to_owned(), // not in the datafile: its default
            staff_tools: true,
            r#type: "plus".to_owned(),
            greeting: "hi".to_owned(),
            tagline: "fresh".to_owned(),
        }
    );

    // Default = the declared defaults.
    assert_eq!(
        PageFlags::default(),
        PageFlags {
            summer_sale: false,
            max_items: 10,
            theme: "light".to_owned(),
            staff_tools: false,
            r#type: "basic".to_owned(),
            greeting: "hi".to_owned(),
            tagline: "fresh".to_owned(),
        }
    );
    assert_eq!(
        PageFlags::keys(),
        [
            "summer-sale",
            "max-items",
            "theme",
            "staff-tools",
            "type",
            "greeting",
            "tagline"
        ]
    );
    let definitions = PageFlags::definitions();
    assert_eq!(definitions[1].description, Some("Items per page"));

    // A whole set can be fixed in tests.
    let fixed = Evaluator::builder()
        .set(PageFlags {
            max_items: 3,
            ..PageFlags::default()
        })
        .build();
    let page: PageFlags = fixed.load().await;
    assert_eq!(page.max_items, 3);

    // Sets of another source load from that source's evaluator.
    let marketing = Evaluator::<Marketing>::builder().build();
    let promo: MarketingFlags = marketing.load().await;
    assert_eq!(promo.hero, Hero::Classic);
}
