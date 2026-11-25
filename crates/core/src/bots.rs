//! OWNER: CoreBots. Bot roster CRUD and the per-bot turn runtime.
//!
//! Each bot has one eternal `bot` thread and one queue task. User messages cancel the running turn and run
//! next; other inputs (routines, worker reports) wait and are batched into one turn.
//!
//! Status: `thinking` while a request streams, `working` while tools run, `waiting` while input is queued
//! behind an interrupt or the current turn, `blocked` on error, `done` briefly after a turn that replied, then `idle`.
