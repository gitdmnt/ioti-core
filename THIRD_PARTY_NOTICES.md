# Third-party notices

This project is licensed under the MIT License (see `LICENSE`). Parts of it are
derived from, or generated with, the third-party works listed below. Each notice
applies only to the material it names.

Dependencies installed by Cargo or Bun (`Cargo.lock`, `bun.lock`) are not
included in this repository; they carry their own licenses.

## oh-my-pi (omp)

Source: https://github.com/can1357/oh-my-pi (packages `@oh-my-pi/*`, crate `pi-edit`)

Material ported or adapted from omp, with the omp version noted in the source
comments where it matters:

- `crates/core/src/tools/hashline/`: the hashline edit engine (from `crates/pi-edit`),
  and the tool descriptions and messages that go with it.
- `crates/core/src/web/`: `web_search` and `web_fetch` (from `src/web` and
  `src/tools/fetch.ts`), including the scrapers, the document converters
  (`markit`, over `pi-utils`), and `search/system-prompt.md` (from
  `src/prompts/system/web-search.md`).
- `crates/core/src/tools/search.rs`: the output format of `grep` (from `tools/grep.ts`).
- `crates/router/`: request and stream behaviour of the wire layer, the thinking
  and effort mapping, the cross-provider history transform (from `pi-ai`
  `transform-messages.ts`), quota handling, and the OAuth flows of the
  subscription providers (from `pi-ai`).
- `crates/router/catalog.json`: generated from the omp bundled model catalog
  (`@oh-my-pi/pi-catalog`) by `scripts/dump-catalog.ts`.

```
MIT License

Copyright (c) 2025 Mario Zechner
Copyright (c) 2025-2026 Can Bölük
Copyright (c) 2026 Stencil Labs, Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## OAuth client identifiers

`crates/router/src/auth/` contains the OAuth client IDs of Claude Code, OpenAI
Codex, GitHub Copilot, xAI, Gemini CLI and Antigravity, and the installed-app
client secret of Antigravity (as omp ships it). These are the public values the
official command-line clients embed; they are not secrets of this project, and
they belong to their respective owners.

## Uicons by Flaticon

The interface icons are Uicons by [Flaticon](https://www.flaticon.com/uicons),
loaded from the npm package `@flaticon/flaticon-uicons` (not included in this
repository). They are used under the Flaticon License, which requires this
attribution: https://www.freepikcompany.com/legal#nav-flaticon

## Tauri

`src-tauri/icons/` are the default icons of the Tauri app template
(https://github.com/tauri-apps/create-tauri-app, MIT or Apache-2.0).
