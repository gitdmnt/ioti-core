//! OWNER: RouterAuth. cloudcode-pa adapter for `api == "google-gemini-cli"` (Gemini CLI, Antigravity); genai cannot send it.

use crate::auth::ResolvedAuth;
use crate::{Context, EventStream, Model, StreamOptions};

pub fn stream(model: &Model, ctx: &Context, opts: &StreamOptions, auth: ResolvedAuth) -> EventStream {
    todo!("RouterAuth: {model:?} {ctx:?} {opts:?} {auth:?}")
}
