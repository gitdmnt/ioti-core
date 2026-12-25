use std::path::Path;
use std::sync::Arc;

use ioti_router::{Content, Model};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::agent::{Tool, ToolCx, ToolOutput};

fn cx(dir: &Path, model: Option<Model>) -> ToolCx {
    ToolCx {
        thread_id: 7,
        cwd: dir.to_path_buf(),
        cancel: CancellationToken::new(),
        spill_dir: None,
        model,
        writable: Vec::new(),
    }
}

fn model(api: &str, input: &[&str]) -> Model {
    Model {
        provider: "p".into(),
        id: "m".into(),
        name: "m".into(),
        api: api.into(),
        base_url: String::new(),
        reasoning: false,
        input: input.iter().map(|s| s.to_string()).collect(),
        cost: Default::default(),
        context_window: 1_000_000,
        max_tokens: 1000,
        headers: Default::default(),
        kind: None,
    }
}

async fn read(path: &str, cx: &ToolCx) -> ToolOutput {
    Arc::new(super::fs::Read)
        .call(json!({ "path": path }), cx)
        .await
}

fn text(out: &ToolOutput) -> String {
    out.content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
    });
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

/// 16-bit PCM WAV of `seconds` of silence.
fn wav(rate: u32, channels: u16, seconds: u32) -> Vec<u8> {
    let data = rate * u32::from(channels) * 2 * seconds;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    out.resize(out.len() + data as usize, 0);
    out
}

/// A one-page PDF whose page shows `lines`, one per text line.
fn pdf(lines: &[&str]) -> Vec<u8> {
    let mut stream = String::from("BT /F1 12 Tf 72 720 Td 14 TL\n");
    for line in lines {
        stream.push_str(&format!("({line}) Tj T*\n"));
    }
    stream.push_str("ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[tokio::test]
async fn images_are_read_inline_by_their_bytes() {
    let dir = tempfile::tempdir().unwrap();
    // Named as text: the bytes decide.
    std::fs::write(dir.path().join("shot.txt"), png(300, 200)).unwrap();
    std::fs::write(dir.path().join("wide.png"), png(3000, 300)).unwrap();
    // Named as an image, but text.
    std::fs::write(dir.path().join("fake.png"), "not an image\n").unwrap();
    let cx = cx(dir.path(), None);

    let out = read("shot.txt", &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert!(
        text(&out).starts_with("[shot.txt] image/png image, 300x200, ")
            && !text(&out).contains('\n'),
        "{}",
        text(&out)
    );
    assert!(
        matches!(&out.content[1], Content::Image { mime_type, data } if mime_type == "image/png" && !data.is_empty())
    );

    let out = read("wide.png", &cx).await;
    let shown = text(&out);
    assert!(
        shown.starts_with("[wide.png] image/png image, 3000x300, ")
            && shown.contains("\n[Image: original 3000x300, displayed at 1568x157."),
        "{shown}"
    );
    let Content::Image { data, .. } = &out.content[1] else {
        panic!("{out:?}")
    };
    assert!(data.len() <= ioti_web::fetch::binary::MAX_INLINE_IMAGE_OUTPUT_BYTES * 4 / 3 + 4);

    let out = read("fake.png", &cx).await;
    assert!(text(&out).ends_with("\n1:not an image"), "{}", text(&out));
    assert_eq!(out.content.len(), 1);
}

#[tokio::test]
async fn pdfs_read_as_untagged_text_with_line_selectors() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "First line of the paper",
        "Second line here",
        "Third line follows",
        "Fourth line ends it",
    ];
    std::fs::write(dir.path().join("paper.pdf"), pdf(&lines)).unwrap();
    let cx = cx(dir.path(), None);

    let out = read("paper.pdf", &cx).await;
    let shown = text(&out);
    assert!(!out.is_error, "{shown}");
    assert!(shown.starts_with("[paper.pdf]\n1|"), "{shown}");
    for line in lines {
        assert!(shown.contains(line), "{shown}");
    }

    let out = read("paper.pdf:2-2:raw", &cx).await;
    let shown = text(&out);
    let all = text(&read("paper.pdf:raw", &cx).await);
    let second = all.lines().nth(1).unwrap();
    assert_eq!(shown, second);

    // No tag, so `edit` cannot patch it.
    let out = Arc::new(super::fs::Edit)
        .call(json!({"input": "[paper.pdf#0000]\nPUT 1.=1:\n+x\n"}), &cx)
        .await;
    assert!(out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read(dir.path().join("paper.pdf")).unwrap(),
        pdf(&lines)
    );

    // Broken PDF bytes say so; a text file that starts like a PDF reads as text.
    std::fs::write(dir.path().join("broken.pdf"), b"%PDF-1.4\n\x00\x01garbage").unwrap();
    let out = read("broken.pdf", &cx).await;
    assert!(
        out.is_error && text(&out).starts_with("Cannot convert the PDF `broken.pdf` to text:"),
        "{}",
        text(&out)
    );
    std::fs::write(dir.path().join("notes.txt"), "%PDF-1.4 header notes\n").unwrap();
    let out = read("notes.txt", &cx).await;
    assert!(
        !out.is_error && text(&out).ends_with("\n1:%PDF-1.4 header notes"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn audio_goes_inline_with_its_properties() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = wav(8000, 1, 2);
    // No extension: the header tells.
    std::fs::write(dir.path().join("voice"), &bytes).unwrap();
    let gemini = model("google-generative-ai", &["text", "image", "audio"]);
    let cx = cx(dir.path(), Some(gemini));
    let out = read("voice", &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        text(&out),
        "[voice] WAV audio (audio/wav), 2.0 s, 8000 Hz, 1 channel, 16-bit, 128 kbps, 31.3KB"
    );
    use base64::Engine;
    assert_eq!(
        out.content[1],
        Content::Audio {
            mime_type: "audio/wav".into(),
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        }
    );
}

/// A model that takes no audio gets what the header tells and the note, and no audio.
#[tokio::test]
async fn models_without_audio_get_its_properties_and_the_note() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("talk.wav"), wav(44100, 2, 1)).unwrap();
    let claude = model("anthropic-messages", &["text", "image"]);
    let out = read("talk.wav", &cx(dir.path(), Some(claude))).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        text(&out),
        "[talk.wav] WAV audio (audio/wav), 1.0 s, 44100 Hz, 2 channels, 16-bit, 1411 kbps, 172.3KB\n[audio omitted: this model does not accept audio]"
    );
    assert_eq!(out.content.len(), 1);

    // An audio model whose API takes other formats says which one it refused.
    let chat = model("openai-completions", &["text", "audio"]);
    std::fs::write(dir.path().join("talk.aiff"), aiff()).unwrap();
    let out = read("talk.aiff", &cx(dir.path(), Some(chat))).await;
    let shown = text(&out);
    assert!(
        shown.starts_with("[talk.aiff] AIFF audio (audio/aiff), ")
            && shown.ends_with("\n[audio omitted: this model does not accept audio/aiff audio]"),
        "{shown}"
    );
    assert_eq!(out.content.len(), 1);
}

#[tokio::test]
async fn audio_over_the_provider_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    // 16 MB of 16 kHz mono: about 21 MB as base64, over Gemini's 20 MB.
    std::fs::write(dir.path().join("long.wav"), wav(16000, 1, 500)).unwrap();
    let gemini = model("google-generative-ai", &["text", "audio"]);
    let out = read("long.wav", &cx(dir.path(), Some(gemini))).await;
    assert!(out.is_error);
    assert_eq!(
        text(&out),
        "Cannot send `long.wav` to this model. This audio is 21.3 MB as base64; the Gemini API takes at most 20 MB of inline data per request."
    );
}

/// An AIFF of one second of 8 kHz mono 16-bit silence.
fn aiff() -> Vec<u8> {
    let frames: u32 = 8000;
    let data = frames * 2;
    let mut out = Vec::new();
    out.extend_from_slice(b"FORM");
    out.extend_from_slice(&(4 + 26 + 16 + data).to_be_bytes());
    out.extend_from_slice(b"AIFFCOMM");
    out.extend_from_slice(&18u32.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&frames.to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    // 8000 as an 80-bit extended float.
    out.extend_from_slice(&[0x40, 0x0B, 0xFA, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(b"SSND");
    out.extend_from_slice(&(8 + data).to_be_bytes());
    out.extend_from_slice(&[0; 8]);
    out.resize(out.len() + data as usize, 0);
    out
}
