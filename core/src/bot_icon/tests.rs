use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::*;
use crate::bots::BotInput;
use crate::roles::{RoleSpec, Roles};

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = ::image::RgbImage::from_pixel(w, h, ::image::Rgb([80, 150, 240]));
    let mut out = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut out),
        ::image::ImageFormat::Png,
    )
    .unwrap();
    out
}

fn setup(dir: &std::path::Path) -> (Arc<Core>, Arc<ioti_router::ScriptedLlm>) {
    use crate::projects::tests::test_model;
    let image = ioti_router::Model {
        provider: "openai".into(),
        id: "gpt-image-2.5-flare".into(),
        kind: Some("image".into()),
        ..test_model()
    };
    let llm = Arc::new(ioti_router::ScriptedLlm::default());
    *llm.image_data.lock().unwrap() = Some(png(300, 200));
    let core = Core::open_in_memory(
        dir.to_path_buf(),
        llm.clone(),
        Arc::new(ioti_router::Catalog::from_models(vec![test_model(), image])),
    )
    .unwrap();
    (core, llm)
}

fn input(name: &str, image_model: bool) -> BotInput {
    let mut roles = Roles::new();
    if image_model {
        roles.insert(
            "image".into(),
            RoleSpec {
                model: Some("openai/gpt-image-2.5-flare".into()),
                effort: None,
            },
        );
    }
    BotInput {
        name: name.into(),
        model: "test/m".into(),
        model_roles: roles,
        ..Default::default()
    }
}

/// Lets the spawned drawing run to its end (the test runtime has one thread).
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// A new bot with an image model gets a drawn icon of a recorded creature in its colour.
#[tokio::test]
async fn a_new_bot_gets_a_drawn_icon() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm) = setup(dir.path());
    let mut events = core.events.subscribe();
    let bot = bots::create(&core, &input("b", true)).unwrap();
    on_created(&core, &bot);
    let subject = bots::get(&core, bot.id).unwrap().avatar_subject;
    assert!(CREATURES.contains(&subject.as_str()), "{subject}");
    settle().await;
    let after = bots::get(&core, bot.id).unwrap();
    assert!(after.avatar.starts_with("data:image/png;base64,"));
    let prompts = llm.image_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains(&format!("one cute {subject}")));
    assert!(prompts[0].contains(colour(bot.id).main));
    let kind: String = core
        .db
        .with(|c| Ok(c.query_row("SELECT thread_kind FROM requests", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(kind, "image");
    let mut seen = false;
    while let Ok(e) = events.try_recv() {
        seen |= matches!(e, CoreEvent::BotChanged { bot_id } if bot_id == bot.id);
    }
    assert!(seen);
}

/// Nothing is drawn without an image model or when the bot was created with its own image.
#[tokio::test]
async fn no_image_model_or_own_image_draws_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm) = setup(dir.path());
    let plain = bots::create(&core, &input("plain", false)).unwrap();
    on_created(&core, &plain);
    let own = bots::create(
        &core,
        &BotInput {
            avatar: "data:image/png;base64,AAAA".into(),
            ..input("own", true)
        },
    )
    .unwrap();
    on_created(&core, &own);
    settle().await;
    assert!(llm.image_prompts.lock().unwrap().is_empty());
    assert_eq!(bots::get(&core, plain.id).unwrap().avatar, "");
    assert_eq!(bots::get(&core, plain.id).unwrap().avatar_subject, "");
    assert_eq!(
        bots::get(&core, own.id).unwrap().avatar,
        "data:image/png;base64,AAAA"
    );
}

/// An image the user sets while the icon is drawn is kept.
#[tokio::test]
async fn an_image_set_meanwhile_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _llm) = setup(dir.path());
    let bot = bots::create(&core, &input("b", true)).unwrap();
    on_created(&core, &bot);
    let mine = BotInput {
        avatar: "data:image/png;base64,MINE".into(),
        ..input("b", true)
    };
    bots::update(&core, bot.id, &mine).unwrap();
    settle().await;
    assert_eq!(
        bots::get(&core, bot.id).unwrap().avatar,
        "data:image/png;base64,MINE"
    );
}

/// A failed drawing leaves the placeholder.
#[tokio::test]
async fn a_failure_keeps_the_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm) = setup(dir.path());
    llm.image_fails.store(true, Ordering::Relaxed);
    let bot = bots::create(&core, &input("b", true)).unwrap();
    on_created(&core, &bot);
    settle().await;
    assert_eq!(llm.image_prompts.lock().unwrap().len(), 1);
    assert_eq!(bots::get(&core, bot.id).unwrap().avatar, "");
}

/// The draw skips creatures other bots use.
#[test]
fn pick_avoids_taken_creatures() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _llm) = setup(dir.path());
    let bot = bots::create(&core, &input("b", false)).unwrap();
    for c in &CREATURES[1..] {
        let other = bots::create(&core, &input(c, false)).unwrap();
        set_subject(&core, other.id, c).unwrap();
    }
    assert_eq!(pick(&core).unwrap(), CREATURES[0]);
    set_subject(&core, bot.id, CREATURES[0]).unwrap();
    assert!(CREATURES.contains(&pick(&core).unwrap().as_str()));
}

/// Redrawing keeps the creature, or draws a different one when asked.
#[tokio::test]
async fn redraw_keeps_or_changes_the_creature() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm) = setup(dir.path());
    let bot = bots::create(&core, &input("b", true)).unwrap();
    let first = redraw(&core, bot.id, false).await.unwrap();
    assert!(CREATURES.contains(&first.avatar_subject.as_str()));
    assert!(first.avatar.starts_with("data:image/png;base64,"));
    let same = redraw(&core, bot.id, false).await.unwrap();
    assert_eq!(same.avatar_subject, first.avatar_subject);
    let other = redraw(&core, bot.id, true).await.unwrap();
    assert_ne!(other.avatar_subject, first.avatar_subject);
    assert_eq!(llm.image_prompts.lock().unwrap().len(), 3);

    llm.image_fails.store(true, Ordering::Relaxed);
    assert!(redraw(&core, bot.id, true).await.is_err());
    assert_eq!(
        bots::get(&core, bot.id).unwrap().avatar_subject,
        other.avatar_subject
    );
}

/// Icons are stored as square PNGs of the avatar size.
#[test]
fn icons_are_cropped_square_and_scaled() {
    use base64::Engine;
    let uri = to_avatar(&png(300, 200)).unwrap();
    let b64 = uri.strip_prefix("data:image/png;base64,").unwrap();
    let data = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    let img = ::image::load_from_memory(&data).unwrap();
    assert_eq!((img.width(), img.height()), (PX, PX));
}
