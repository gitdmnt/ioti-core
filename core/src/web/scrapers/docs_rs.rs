//! docs.rs (omp `web/scrapers/docs-rs.ts`): renders module and item pages from the crate's
//! rustdoc JSON (`/crate/{name}/{version}/json.gz`), cached on disk per crate version
//! (per day for `latest`).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{
    Aborted, MAX_BYTES, RenderResult, ResultOpts, build_result, cancellable, client, now_iso,
};

const USER_AGENT: &str = concat!("omp/", env!("CARGO_PKG_VERSION"));
const DOCS_RS_CACHE_FILENAME: &str = "rustdoc.json";
/// Hard ceiling for decompressed rustdoc JSON: a 50 MB compressed payload can expand far
/// enough to OOM without a cap. Exceeding it yields no result.
pub const MAX_RUSTDOC_GUNZIP_BYTES: u64 = 256 * 1024 * 1024;

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

// --- URL parsing ---

struct DocsRsTarget {
    crate_name: String,
    version: String,
    /// e.g. `["serde", "de"]` for a submodule, `["serde"]` for root
    module_path: Vec<String>,
    /// e.g. "Serialize"
    item_name: Option<String>,
}

fn parse_docs_rs_url(url: &str) -> Option<DocsRsTarget> {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(struct|trait|fn|enum|macro|type|constant|static|attr|derive|union|primitive)\.(.+)\.html$").unwrap()
    });
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("docs.rs") {
        return None;
    }
    let segments: Vec<&str> = parsed
        .path()
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    // Skip /crate/{name}/{version} overview pages — those are docs.rs chrome, not rustdoc
    if segments.first() == Some(&"crate") {
        return None;
    }
    // Rustdoc pages: /{crate}/{version}/{crate_path}/[item.html]
    if segments.len() < 3 {
        return None;
    }
    let mut rest: Vec<String> = segments[2..].iter().map(|s| s.to_string()).collect();
    let mut item_name = None;
    if let Some(last) = rest.last().cloned() {
        if let Some(m) = ITEM.captures(&last) {
            // m[1] is the item kind (struct, trait, fn, ...); lookup is by name only.
            item_name = Some(m[2].to_string());
            rest.pop();
        } else if last == "index.html" {
            rest.pop();
        }
    }
    Some(DocsRsTarget {
        crate_name: segments[0].to_string(),
        version: segments[1].to_string(),
        module_path: rest,
        item_name,
    })
}

// --- Type rendering ---

fn has(v: &Value, key: &str) -> bool {
    v.get(key).is_some()
}

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn render_type(ty: &Value, depth: usize) -> String {
    if !truthy(ty) || depth > 10 {
        return "_".into();
    }
    if let Value::String(s) = ty {
        return s.clone();
    }
    if has(ty, "generic") {
        return s(&ty["generic"]);
    }
    if has(ty, "primitive") {
        return s(&ty["primitive"]);
    }
    if has(ty, "infer") {
        return "_".into();
    }
    if has(ty, "resolved_path") {
        let rp = &ty["resolved_path"];
        if let Some(args) = rp["args"]["angle_bracketed"]["args"].as_array()
            && !args.is_empty()
        {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| {
                    if a.is_object() && has(a, "type") {
                        render_type(&a["type"], depth + 1)
                    } else if a.is_object() && has(a, "lifetime") {
                        format!("'{}", s(&a["lifetime"]))
                    } else {
                        "_".into()
                    }
                })
                .collect();
            return format!("{}<{}>", s(&rp["path"]), rendered.join(", "));
        }
        return s(&rp["path"]);
    }
    if has(ty, "borrowed_ref") {
        let br = &ty["borrowed_ref"];
        let lt = if truthy(&br["lifetime"]) {
            format!("'{} ", s(&br["lifetime"]))
        } else {
            String::new()
        };
        let mutability = if truthy(&br["is_mutable"]) {
            "mut "
        } else {
            ""
        };
        return format!("&{lt}{mutability}{}", render_type(&br["type"], depth + 1));
    }
    if has(ty, "tuple") {
        let items: Vec<String> = ty["tuple"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| render_type(t, depth + 1))
            .collect();
        return format!("({})", items.join(", "));
    }
    if has(ty, "slice") {
        return format!("[{}]", render_type(&ty["slice"], depth + 1));
    }
    if has(ty, "array") {
        let arr = &ty["array"];
        return format!(
            "[{}; {}]",
            render_type(&arr["type"], depth + 1),
            s(&arr["len"])
        );
    }
    if has(ty, "raw_pointer") {
        let rp = &ty["raw_pointer"];
        let m = if truthy(&rp["is_mutable"]) {
            "mut"
        } else {
            "const"
        };
        return format!("*{m} {}", render_type(&rp["type"], depth + 1));
    }
    if has(ty, "qualified_path") {
        let qp = &ty["qualified_path"];
        let self_ = render_type(&qp["self_type"], depth + 1);
        if truthy(&qp["trait_"]) {
            return format!(
                "<{self_} as {}>::{}",
                render_type(&qp["trait_"], depth + 1),
                s(&qp["name"])
            );
        }
        return format!("{self_}::{}", s(&qp["name"]));
    }
    if has(ty, "impl_trait") {
        let parts: Vec<String> = ty["impl_trait"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|b| {
                if truthy(&b["trait_bound"]) {
                    render_type(&b["trait_bound"]["trait"], depth + 1)
                } else {
                    "?".into()
                }
            })
            .collect();
        return format!("impl {}", parts.join(" + "));
    }
    if has(ty, "dyn_trait") {
        let dt = &ty["dyn_trait"];
        let parts: Vec<String> = dt["traits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| render_type(&t["trait"], depth + 1))
            .collect();
        let lt = if truthy(&dt["lifetime"]) {
            format!(" + '{}", s(&dt["lifetime"]))
        } else {
            String::new()
        };
        return format!("dyn {}{lt}", parts.join(" + "));
    }
    if has(ty, "function_pointer") {
        return "fn(...)".into();
    }
    "_".into()
}

fn render_generics(generics: &Value) -> String {
    let params: Vec<String> = generics["params"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| truthy(&p["kind"]) && !has(&p["kind"], "lifetime"))
        .map(|p| s(&p["name"]))
        .collect();
    if params.is_empty() {
        return String::new();
    }
    format!("<{}>", params.join(", "))
}

// --- Item rendering ---

fn render_function_sig(name: &str, f: &Value) -> String {
    let mut parts = Vec::new();
    if truthy(&f["is_const"]) {
        parts.push("const");
    }
    if truthy(&f["is_async"]) {
        parts.push("async");
    }
    if truthy(&f["is_unsafe"]) {
        parts.push("unsafe");
    }
    parts.push("fn");
    let generics = render_generics(&f["generics"]);
    let inputs: Vec<String> = f["sig"]["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pair| {
            let arg = &pair[0];
            let ty = render_type(&pair[1], 0);
            if arg.as_str() == Some("self") {
                ty
            } else {
                format!("{}: {ty}", s(arg))
            }
        })
        .collect();
    let output = if truthy(&f["sig"]["output"]) {
        format!(" -> {}", render_type(&f["sig"]["output"], 0))
    } else {
        String::new()
    };
    format!(
        "{} {name}{generics}({}){output}",
        parts.join(" "),
        inputs.join(", ")
    )
}

fn render_item_decl(item: &Value) -> Option<String> {
    let inner = &item["inner"];
    let name = s(&item["name"]);
    if has(inner, "function") {
        let n = item["name"].as_str().unwrap_or("?");
        return Some(render_function_sig(n, &inner["function"]));
    }
    if has(inner, "struct") {
        return Some(format!(
            "struct {name}{}",
            render_generics(&inner["struct"]["generics"])
        ));
    }
    if has(inner, "enum") {
        return Some(format!(
            "enum {name}{}",
            render_generics(&inner["enum"]["generics"])
        ));
    }
    if has(inner, "trait") {
        let t = &inner["trait"];
        let prefix = if truthy(&t["is_unsafe"]) {
            "unsafe "
        } else {
            ""
        };
        return Some(format!(
            "{prefix}trait {name}{}",
            render_generics(&t["generics"])
        ));
    }
    if has(inner, "type_alias") {
        let ta = &inner["type_alias"];
        let ty = if truthy(&ta["type"]) {
            format!(" = {}", render_type(&ta["type"], 0))
        } else {
            String::new()
        };
        return Some(format!(
            "type {name}{}{ty}",
            render_generics(&ta["generics"])
        ));
    }
    if has(inner, "macro_def") {
        return Some(format!("macro {name}!(...)"));
    }
    if has(inner, "constant") {
        let c = &inner["constant"];
        let value = if truthy(&c["value"]) {
            format!(" = {}", s(&c["value"]))
        } else {
            String::new()
        };
        return Some(format!(
            "const {name}: {}{value}",
            render_type(&c["type"], 0)
        ));
    }
    None
}

fn item_kind_from_inner(inner: &Value) -> String {
    inner
        .as_object()
        .and_then(|m| m.keys().next().cloned())
        .unwrap_or_else(|| "unknown".into())
}

fn lookup<'v>(index: &'v Value, id: &Value) -> Option<&'v Value> {
    let key = match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    index.get(&key).filter(|v| truthy(v))
}

fn ids(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Find an item by name in a module, following `use` re-exports.
fn find_item_in_module<'v>(module: &Value, name: &str, index: &'v Value) -> Option<&'v Value> {
    let items = module["inner"]["module"]["items"].as_array()?;
    for id in items {
        let Some(item) = lookup(index, id) else {
            continue;
        };
        if item["name"].as_str() == Some(name) {
            return Some(item);
        }
        // Re-export: `pub use some::path::Name`
        if has(&item["inner"], "use") {
            let use_ = &item["inner"]["use"];
            if use_["name"].as_str() == Some(name)
                && !use_["id"].is_null()
                && let Some(target) = lookup(index, &use_["id"])
            {
                return Some(target);
            }
        }
    }
    None
}

// --- Cache ---

fn sanitize_cache_segment(value: &str) -> String {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
    UNSAFE.replace_all(value, "_").into_owned()
}

fn cache_version_segment(version: &str) -> String {
    if version != "latest" {
        return sanitize_cache_segment(version);
    }
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// `<data dir>/webcache` next to the harness database (omp's `webcache` root subdir);
/// the system temp dir for an in-memory database.
fn cache_dir(cx: &WebCx) -> PathBuf {
    let db_path = cx
        .env
        .db
        .with(|conn| Ok(conn.path().map(str::to_string)))
        .ok()
        .flatten()
        .filter(|p| !p.is_empty());
    match db_path.as_deref().and_then(|p| Path::new(p).parent()) {
        Some(dir) => dir.join("webcache"),
        None => std::env::temp_dir().join("webcache"),
    }
}

fn cache_path(cx: &WebCx, target: &DocsRsTarget) -> PathBuf {
    let krate = sanitize_cache_segment(&target.crate_name);
    let version = cache_version_segment(&target.version);
    cache_dir(cx)
        .join(format!("docsrs_{krate}_{version}"))
        .join(DOCS_RS_CACHE_FILENAME)
}

/// Cached crate and its mtime as the fetch time.
async fn read_cached_crate(path: &Path) -> Option<(Value, String)> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(t) => t,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %e, "Failed to read docs.rs cache");
            }
            return None;
        }
    };
    let mtime = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let krate: Value = serde_json::from_str(&text).ok()?;
    if !truthy(&krate["index"]) {
        return None;
    }
    let fetched_at = chrono::DateTime::<chrono::Utc>::from(mtime)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Some((krate, fetched_at))
}

async fn write_cached_crate(path: &Path, json: &str) {
    let result = async {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(path, json).await
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(path = %path.display(), error = %e, "Failed to write docs.rs cache");
    }
}

/// Decompress a rustdoc gzip payload with the output-size cap applied; `None` past the cap.
fn gunzip_rustdoc_json(compressed: &[u8]) -> Option<String> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(compressed)
        .take(MAX_RUSTDOC_GUNZIP_BYTES + 1)
        .read_to_end(&mut out)
        .ok()?;
    if out.len() as u64 > MAX_RUSTDOC_GUNZIP_BYTES {
        return None;
    }
    String::from_utf8(out).ok()
}

/// Download and decompress the rustdoc JSON; `Ok(None)` on any failure.
async fn fetch_rustdoc(
    json_url: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let work = async {
        let response = client()
            .get(json_url)
            .header("user-agent", USER_AGENT)
            .header("accept", "application/gzip")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut stream = response.bytes_stream();
        let mut compressed = Vec::new();
        while let Some(chunk) = stream.next().await {
            compressed.extend_from_slice(&chunk.ok()?);
            if compressed.len() > MAX_BYTES {
                break;
            }
        }
        tokio::task::spawn_blocking(move || gunzip_rustdoc_json(&compressed))
            .await
            .ok()
            .flatten()
    };
    let deadline = Duration::from_secs_f64(timeout.max(0.001));
    Ok(
        cancellable(&cx.cancel, tokio::time::timeout(deadline, work))
            .await?
            .ok()
            .flatten(),
    )
}

// --- Main handler ---

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Some(target) = parse_docs_rs_url(url) else {
        return Ok(None);
    };
    let cache_path = cache_path(cx, &target);
    let (krate, fetched_at, notes) = match read_cached_crate(&cache_path).await {
        Some((krate, fetched_at)) => (
            krate,
            fetched_at,
            vec!["Loaded from docs.rs rustdoc JSON cache".to_string()],
        ),
        None => {
            let fetched_at = now_iso();
            let json_url = format!(
                "https://docs.rs/crate/{}/{}/json.gz",
                target.crate_name, target.version
            );
            let Some(json_str) = fetch_rustdoc(&json_url, timeout, cx).await? else {
                return Ok(None);
            };
            let krate: Value = serde_json::from_str(&json_str).unwrap_or(Value::Null);
            if truthy(&krate["index"]) {
                write_cached_crate(&cache_path, &json_str).await;
            }
            (
                krate,
                fetched_at,
                vec!["Fetched via docs.rs rustdoc JSON".to_string()],
            )
        }
    };
    let index = &krate["index"];
    if !truthy(index) {
        return Ok(None);
    }

    // Find the target module by walking the module path
    let Some(mut current) = lookup(index, &krate["root"]) else {
        return Ok(None);
    };
    // Walk into submodules (skip the first segment, the crate name itself)
    for seg in target.module_path.iter().skip(1) {
        let Some(items) = current["inner"]["module"]["items"].as_array() else {
            return Ok(None);
        };
        let child = items
            .iter()
            .filter_map(|id| lookup(index, id))
            .find(|it| it["name"].as_str() == Some(seg.as_str()) && has(&it["inner"], "module"));
        let Some(child) = child else {
            return Ok(None);
        };
        current = child;
    }

    let md = match &target.item_name {
        Some(name) => {
            let Some(found) = find_item_in_module(current, name, index) else {
                return Ok(None);
            };
            render_single_item(found, index, &krate)
        }
        None => render_module(current, index, &krate, &target),
    };
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "docs.rs",
            fetched_at: &fetched_at,
            notes,
            ..Default::default()
        },
    )))
}

// --- Rendering ---

fn render_impl_trait(trait_: &Value) -> String {
    render_type(
        &json!({ "resolved_path": { "path": trait_["path"], "args": trait_["args"] } }),
        0,
    )
}

fn doc_suffix(item: &Value) -> String {
    match item["docs"].as_str().filter(|d| !d.is_empty()) {
        Some(d) => format!(" — {}", first_line(d)),
        None => String::new(),
    }
}

fn impl_data<'v>(index: &'v Value, id: &Value) -> Option<&'v Value> {
    let item = lookup(index, id)?;
    has(&item["inner"], "impl").then(|| &item["inner"]["impl"])
}

fn collect_inherent_method_lines(impl_ids: &[Value], index: &Value) -> Vec<String> {
    let mut methods = Vec::new();
    for impl_id in impl_ids {
        let Some(data) = impl_data(index, impl_id) else {
            continue;
        };
        if truthy(&data["is_synthetic"]) || truthy(&data["trait"]) || truthy(&data["blanket_impl"])
        {
            continue;
        }
        for m_id in ids(&data["items"]) {
            let Some(method) = lookup(index, m_id) else {
                continue;
            };
            let Some(name) = method["name"].as_str().filter(|n| !n.is_empty()) else {
                continue;
            };
            if !has(&method["inner"], "function") {
                continue;
            }
            let sig = render_function_sig(name, &method["inner"]["function"]);
            methods.push(format!("- `{sig}`{}", doc_suffix(method)));
        }
    }
    methods
}

fn collect_explicit_trait_impl_names(impl_ids: &[Value], index: &Value) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for impl_id in impl_ids {
        let Some(data) = impl_data(index, impl_id) else {
            continue;
        };
        if truthy(&data["is_synthetic"]) || truthy(&data["blanket_impl"]) || !truthy(&data["trait"])
        {
            continue;
        }
        let name = render_impl_trait(&data["trait"]);
        if seen.insert(name.clone()) {
            names.push(name);
        }
    }
    names
}

fn crate_version_footer(krate: &Value) -> String {
    match krate["crate_version"].as_str().filter(|v| !v.is_empty()) {
        Some(v) => format!("---\n*{v}*\n"),
        None => String::new(),
    }
}

fn render_single_item(item: &Value, index: &Value, krate: &Value) -> String {
    let inner = &item["inner"];
    let decl = render_item_decl(item);
    let kind = item_kind_from_inner(inner);
    let mut md = format!("# {kind} {}\n\n", s(&item["name"]));
    if truthy(&item["deprecation"]) {
        let note = &item["deprecation"]["note"];
        let note = if truthy(note) {
            format!(": {}", s(note))
        } else {
            String::new()
        };
        md.push_str(&format!("> **Deprecated**{note}\n\n"));
    }
    if let Some(decl) = decl {
        md.push_str(&format!("```rust\n{decl}\n```\n\n"));
    }
    if let Some(docs) = item["docs"].as_str().filter(|d| !d.is_empty()) {
        md.push_str(&format!("{docs}\n\n"));
    }

    // For structs/enums/traits, show their methods and associated items
    if ["struct", "enum", "trait", "union"]
        .iter()
        .any(|k| has(inner, k))
    {
        let impls = ids(&inner[kind.as_str()]["impls"]);
        let trait_items = ids(&inner[kind.as_str()]["items"]);
        if !trait_items.is_empty() {
            let mut required = Vec::new();
            let mut provided = Vec::new();
            for id in trait_items {
                let Some(child) = lookup(index, id) else {
                    continue;
                };
                if has(&child["inner"], "function") {
                    let f = &child["inner"]["function"];
                    let sig = render_function_sig(child["name"].as_str().unwrap_or("?"), f);
                    let line = format!("- `{sig}`{}", doc_suffix(child));
                    if truthy(&f["has_body"]) {
                        provided.push(line);
                    } else {
                        required.push(line);
                    }
                } else if has(&child["inner"], "assoc_type") {
                    required.push(format!(
                        "- `type {}`{}",
                        s(&child["name"]),
                        doc_suffix(child)
                    ));
                }
            }
            if !required.is_empty() {
                md.push_str(&format!(
                    "## Required Methods\n\n{}\n\n",
                    required.join("\n")
                ));
            }
            if !provided.is_empty() {
                md.push_str(&format!(
                    "## Provided Methods\n\n{}\n\n",
                    provided.join("\n")
                ));
            }
        }
        let methods = collect_inherent_method_lines(impls, index);
        if !methods.is_empty() {
            md.push_str(&format!("## Methods\n\n{}\n\n", methods.join("\n")));
        }
        let trait_impls = collect_explicit_trait_impl_names(impls, index);
        if !trait_impls.is_empty() {
            let lines: Vec<String> = trait_impls.iter().map(|t| format!("- {t}")).collect();
            md.push_str(&format!(
                "## Trait Implementations\n\n{}\n\n",
                lines.join("\n")
            ));
        }
    }

    // For enums, show variants
    if has(inner, "enum") {
        let lines: Vec<String> = ids(&inner["enum"]["variants"])
            .iter()
            .filter_map(|id| lookup(index, id))
            .filter_map(|v| {
                let name = v["name"].as_str().filter(|n| !n.is_empty())?;
                Some(format!("- `{name}`{}", doc_suffix(v)))
            })
            .collect();
        if !lines.is_empty() {
            md.push_str(&format!("## Variants\n\n{}\n\n", lines.join("\n")));
        }
    }
    md.push_str(&crate_version_footer(krate));
    md
}

struct GroupItem {
    name: String,
    docs: String,
    decl: Option<String>,
}

fn render_module(module: &Value, index: &Value, krate: &Value, target: &DocsRsTarget) -> String {
    const KIND_ORDER: [&str; 9] = [
        "module",
        "macro_def",
        "struct",
        "enum",
        "trait",
        "function",
        "type_alias",
        "constant",
        "static",
    ];
    let kind_label = |kind: &str| match kind {
        "module" => "Modules",
        "macro_def" => "Macros",
        "struct" => "Structs",
        "enum" => "Enums",
        "trait" => "Traits",
        "function" => "Functions",
        "type_alias" => "Type Aliases",
        "constant" => "Constants",
        "static" => "Statics",
        _ => "Unions",
    };

    let mut md = format!("# {}\n\n", target.module_path.join("::"));
    if let Some(docs) = module["docs"].as_str().filter(|d| !d.is_empty()) {
        md.push_str(&format!("{docs}\n\n"));
    }
    let Some(items) = module["inner"]["module"]["items"].as_array() else {
        return md;
    };

    // Group items by kind, resolving re-exports
    let mut groups: HashMap<String, Vec<GroupItem>> = HashMap::new();
    for id in items {
        let Some(mut item) = lookup(index, id) else {
            continue;
        };
        let mut display_name = item["name"].as_str().map(str::to_string);
        if has(&item["inner"], "use") {
            let use_ = &item["inner"]["use"];
            display_name = use_["name"].as_str().map(str::to_string);
            if use_["id"].is_null() {
                continue;
            }
            match lookup(index, &use_["id"]) {
                Some(resolved) => item = resolved,
                None => continue,
            }
        }
        let Some(display_name) = display_name.filter(|n| !n.is_empty()) else {
            continue;
        };
        // Skip private/hidden items
        let vis = &item["visibility"];
        if vis.as_str() == Some("crate") || has(vis, "restricted") {
            continue;
        }
        let kind = item_kind_from_inner(&item["inner"]);
        groups.entry(kind).or_default().push(GroupItem {
            name: display_name,
            docs: first_line(item["docs"].as_str().unwrap_or("")),
            decl: render_item_decl(item),
        });
    }

    for kind in KIND_ORDER {
        let Some(items) = groups.get(kind).filter(|g| !g.is_empty()) else {
            continue;
        };
        md.push_str(&format!("## {}\n\n", kind_label(kind)));
        for item in items {
            let docs = if item.docs.is_empty() {
                String::new()
            } else {
                format!(" — {}", item.docs)
            };
            match &item.decl {
                Some(decl) if kind == "function" => md.push_str(&format!("- `{decl}`{docs}\n")),
                _ => md.push_str(&format!("- **{}**{docs}\n", item.name)),
            }
        }
        md.push('\n');
    }
    md.push_str(&crate_version_footer(krate));
    md
}

fn first_line(s: &str) -> String {
    let line = s.split('\n').next().unwrap_or("").trim();
    let units: Vec<u16> = line.encode_utf16().collect();
    if units.len() > 200 {
        return format!("{}...", String::from_utf16_lossy(&units[..197]));
    }
    line.to_string()
}
