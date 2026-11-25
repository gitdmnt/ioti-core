//! Site-specific URL renderers (omp `web/scrapers`): each returns `Ok(None)` for URLs it does not own.
//! `HANDLERS` keeps omp's dispatch order; the first handler that renders a URL wins.

pub mod utils;

mod artifacthub;
mod arxiv;
mod aur;
mod biorxiv;
mod bluesky;
mod brew;
mod cheatsh;
mod chocolatey;
mod choosealicense;
mod cisa_kev;
mod clojars;
mod coingecko;
mod crates_io;
mod crossref;
mod devto;
mod discogs;
mod discourse;
mod dockerhub;
mod docs_rs;
mod fdroid;
mod firefox_addons;
mod flathub;
mod github;
mod github_gist;
mod gitlab;
mod go_pkg;
mod hackage;
mod hackernews;
mod hex;
mod huggingface;
mod iacr;
mod jetbrains_marketplace;
mod lemmy;
mod lobsters;
mod mastodon;
mod maven;
mod mdn;
mod metacpan;
mod musicbrainz;
mod npm;
mod nuget;
mod nvd;
mod ollama;
mod open_vsx;
mod opencorporates;
mod openlibrary;
mod orcid;
mod osv;
mod packagist;
mod pub_dev;
mod pubmed;
mod pypi;
mod rawg;
mod readthedocs;
mod reddit;
mod repology;
mod rfc;
mod rubygems;
mod searchcode;
mod sec_edgar;
mod semantic_scholar;
mod snapcraft;
mod sourcegraph;
mod spdx;
mod spotify;
mod stackoverflow;
mod terraform;
mod tldr;
mod twitter;
mod vimeo;
mod vscode_marketplace;
mod w3c;
mod wikidata;
mod wikipedia;
mod youtube;

use futures::future::BoxFuture;

use super::WebCx;
use super::http::{Aborted, RenderResult};

/// `(url, timeout_secs, cx)`: `Ok(None)` when the URL is not this site's or its API gave nothing usable.
pub type Handler =
    for<'a> fn(&'a str, f64, &'a WebCx) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>>;

pub const HANDLERS: &[Handler] = &[
    github_gist::handle,
    github::handle,
    gitlab::handle,
    youtube::handle,
    vimeo::handle,
    spotify::handle,
    discogs::handle,
    musicbrainz::handle,
    rawg::handle,
    twitter::handle,
    bluesky::handle,
    mastodon::handle,
    lemmy::handle,
    hackernews::handle,
    lobsters::handle,
    reddit::handle,
    discourse::handle,
    stackoverflow::handle,
    devto::handle,
    mdn::handle,
    docs_rs::handle,
    readthedocs::handle,
    searchcode::handle,
    sourcegraph::handle,
    tldr::handle,
    cheatsh::handle,
    npm::handle,
    firefox_addons::handle,
    vscode_marketplace::handle,
    nuget::handle,
    chocolatey::handle,
    clojars::handle,
    brew::handle,
    pypi::handle,
    crates_io::handle,
    dockerhub::handle,
    fdroid::handle,
    flathub::handle,
    go_pkg::handle,
    hex::handle,
    packagist::handle,
    pub_dev::handle,
    maven::handle,
    jetbrains_marketplace::handle,
    open_vsx::handle,
    artifacthub::handle,
    rubygems::handle,
    terraform::handle,
    aur::handle,
    hackage::handle,
    metacpan::handle,
    repology::handle,
    snapcraft::handle,
    huggingface::handle,
    ollama::handle,
    arxiv::handle,
    biorxiv::handle,
    crossref::handle,
    iacr::handle,
    orcid::handle,
    semantic_scholar::handle,
    pubmed::handle,
    rfc::handle,
    cisa_kev::handle,
    nvd::handle,
    osv::handle,
    coingecko::handle,
    opencorporates::handle,
    sec_edgar::handle,
    openlibrary::handle,
    choosealicense::handle,
    w3c::handle,
    spdx::handle,
    wikidata::handle,
    wikipedia::handle,
];
