//! Service clients shared by search providers and fetch readers (omp `web/kagi.ts`,
//! `web/parallel.ts`, `web/firecrawl.ts`, `web/x.ts`).

pub mod firecrawl;
pub mod kagi;
pub mod parallel;
pub mod x;
