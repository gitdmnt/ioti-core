//! OWNER: CoreBots. Bot icons drawn by the bot's `image` role model: one creature per bot, one shared style.

use std::sync::Arc;

use rand::TryRng;
use rusqlite::params;

use crate::tools::image::{self, image_model};
use crate::{Core, CoreEvent, bots};

/// Side of the stored icon, as the avatar picker crops it.
const PX: u32 = 256;

/// The subjects drawn from: one creature each, simple enough to read in a small circle.
pub const CREATURES: &[&str] = &[
    "fox",
    "rabbit",
    "cat",
    "shiba inu",
    "bear",
    "panda",
    "red panda",
    "raccoon",
    "otter",
    "hedgehog",
    "hamster",
    "squirrel",
    "koala",
    "sloth",
    "deer",
    "sheep",
    "pig",
    "elephant",
    "giraffe",
    "lion",
    "tiger",
    "seal",
    "capybara",
    "mouse",
    "bat",
    "penguin",
    "owl",
    "parrot",
    "flamingo",
    "duck",
    "chick",
    "sparrow",
    "toucan",
    "puffin",
    "hummingbird",
    "swan",
    "goldfish",
    "pufferfish",
    "clownfish",
    "whale",
    "dolphin",
    "octopus",
    "jellyfish",
    "seahorse",
    "crab",
    "sea turtle",
    "axolotl",
    "frog",
    "chameleon",
    "gecko",
    "bee",
    "ladybug",
    "butterfly",
    "snail",
    "stag beetle",
];

/// One of the six bot colours (`--c1`..`--c6` in App.css, light theme), as the image prompt names it.
pub struct Colour {
    pub name: &'static str,
    pub main: &'static str,
    pub pale: &'static str,
}

/// Same order as App.css, so a bot's icon matches its colour elsewhere (`--c{id % 6 + 1}`).
pub const COLOURS: [Colour; 6] = [
    Colour {
        name: "soft blue",
        main: "#539af2",
        pale: "#e1f0ff",
    },
    Colour {
        name: "fresh green",
        main: "#45b164",
        pale: "#e1f5e4",
    },
    Colour {
        name: "warm amber",
        main: "#da950b",
        pale: "#fbecd9",
    },
    Colour {
        name: "candy pink",
        main: "#db6ea5",
        pale: "#ffe7f1",
    },
    Colour {
        name: "lavender purple",
        main: "#a780e6",
        pale: "#f1eaff",
    },
    Colour {
        name: "turquoise",
        main: "#00b4bc",
        pale: "#d8f5f6",
    },
];

pub fn colour(bot_id: i64) -> &'static Colour {
    &COLOURS[bot_id.rem_euclid(6) as usize]
}

/// The style every bot icon shares; only the creature and the colour change. Swap the style here.
pub fn prompt(creature: &str, c: &Colour) -> String {
    format!(
        "App avatar icon of one cute {creature}. Bold, rounded flat vector illustration, like a modern \
         sticker icon set. The {creature} is centered and fills about 70% of a square canvas, all of it \
         inside the inscribed circle so a round crop cuts nothing, head and body together, built from a \
         few big simple shapes with smooth continuous-curvature corners and no sharp points. Thick uniform dark navy outline (#182e4b) with rounded joins. Colors: the body is \
         {name} ({main}), with one lighter tint of it for the face or belly, white highlights, dark navy \
         eyes; no other colors except a tiny warm orange (#ffc334) accent such as a cheek or a beak. \
         Background: a flat solid fill of very pale {name} ({pale}) over the whole square, no circle, no \
         frame, no border. Friendly calm face with small simple eyes. No gradients, no texture, no \
         shading, no drop shadow, no text. Must stay recognizable at 32 pixels.",
        name = c.name,
        main = c.main,
        pale = c.pale,
    )
}

/// After a bot is created without an image: draws its icon in the background when it has an image model.
pub fn on_created(core: &Arc<Core>, bot: &bots::Bot) {
    if !bot.avatar.is_empty() || image_model(bot).is_none() {
        return;
    }
    let subject = match pick(core).and_then(|s| set_subject(core, bot.id, &s).map(|()| s)) {
        Ok(s) => s,
        Err(e) => return tracing::warn!("bot {} icon: {e:#}", bot.id),
    };
    let spawner = core.clone();
    let core = core.clone();
    let bot = bot.clone();
    spawner.spawn(async move {
        let r = async {
            let avatar = draw(&core, &bot, &subject).await?;
            // Only over the placeholder: an image the user set meanwhile stays.
            let n = core.db.with(|c| {
                Ok(c.execute(
                    "UPDATE bots SET avatar = ?1 WHERE id = ?2 AND avatar = ''",
                    params![avatar, bot.id],
                )?)
            })?;
            anyhow::Ok(n == 1)
        };
        match r.await {
            Ok(true) => changed(&core, bot.id),
            Ok(false) => {}
            Err(e) => tracing::warn!("bot {} icon ({subject}): {e:#}", bot.id),
        }
    });
}

/// Draws the bot's icon again and sets it: the same creature, or a newly drawn one (also when it has none).
pub async fn redraw(core: &Arc<Core>, bot_id: i64, new_subject: bool) -> anyhow::Result<bots::Bot> {
    let bot = bots::get(core, bot_id)?;
    let subject = match bot.avatar_subject.as_str() {
        s if !new_subject && !s.is_empty() => s.to_string(),
        _ => pick(core)?,
    };
    let avatar = draw(core, &bot, &subject).await?;
    core.db.with(|c| {
        Ok(c.execute(
            "UPDATE bots SET avatar = ?1, avatar_subject = ?2 WHERE id = ?3",
            params![avatar, subject, bot_id],
        )?)
    })?;
    changed(core, bot_id);
    bots::get(core, bot_id)
}

/// A creature from the OS random source that no bot uses now.
fn pick(core: &Core) -> anyhow::Result<String> {
    let taken: Vec<String> = core.db.with(|c| {
        Ok(
            c.prepare("SELECT avatar_subject FROM bots WHERE avatar_subject != ''")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        )
    })?;
    let free: Vec<&str> = CREATURES
        .iter()
        .copied()
        .filter(|c| !taken.iter().any(|t| t == c))
        .collect();
    let pool = if free.is_empty() {
        CREATURES.to_vec()
    } else {
        free
    };
    let n = rand::rngs::SysRng.try_next_u64()?;
    Ok(pool[(n % pool.len() as u64) as usize].to_string())
}

fn set_subject(core: &Core, bot_id: i64, subject: &str) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "UPDATE bots SET avatar_subject = ?1 WHERE id = ?2",
            params![subject, bot_id],
        )?;
        Ok(())
    })
}

/// Generates the icon with the bot's image model; returns it as a PNG data URI.
async fn draw(core: &Core, bot: &bots::Bot, subject: &str) -> anyhow::Result<String> {
    let model_ref = image_model(bot)
        .ok_or_else(|| anyhow::anyhow!("no model is set for the bot's `image` role"))?;
    let model = core.catalog.get(&model_ref).ok_or_else(|| {
        anyhow::anyhow!("the `image` role's model `{model_ref}` is not in the catalog")
    })?;
    let req = ioti_router::ImageRequest {
        prompt: prompt(subject, colour(bot.id)),
        size: Some("1024x1024".into()),
        quality: Some("medium".into()),
        count: 1,
        cancel: None,
    };
    let result = core.llm.generate_image(&model, &req).await;
    image::record(core, bot.id, None, &model, &result);
    let out = result?;
    let img = out
        .images
        .first()
        .ok_or_else(|| anyhow::anyhow!("{model_ref} returned no image"))?;
    to_avatar(&img.data)
}

/// Center-crops an image to a square and scales it to the stored icon size, as a PNG data URI.
pub fn to_avatar(data: &[u8]) -> anyhow::Result<String> {
    use base64::Engine;
    let img = ::image::load_from_memory(data)?;
    let side = img.width().min(img.height());
    let img = img
        .crop_imm(
            (img.width() - side) / 2,
            (img.height() - side) / 2,
            side,
            side,
        )
        .resize_exact(PX, PX, ::image::imageops::FilterType::Lanczos3);
    let mut png = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut png),
        ::image::ImageFormat::Png,
    )?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    ))
}

fn changed(core: &Arc<Core>, bot_id: i64) {
    core.emit(CoreEvent::BotChanged { bot_id });
    crate::discord::bot_updated(core, bot_id);
}

#[cfg(test)]
mod tests;
