//! The 14-day consumption fold: descriptive platform totals for the
//! consistency page.
//!
//! Nothing here scores, judges, or targets anything. The report answers one
//! question — where the last fourteen civil days of logged time went, by
//! platform — and leaves every verdict to [`crate::rules`].
//!
//! # Overlap-shared seconds, not gross time
//!
//! Every number is an integer number of **overlap-shared seconds**: the fold
//! credits each event with its stored `distributed_duration_seconds`, the share
//! of the time it occupies that the digest computed by splitting overlaps
//! evenly among the events covering them. Two fully overlapping 1h blocks
//! therefore contribute their shares, not 2h each, so overlaps are no longer
//! double-counted. A `NULL` value (never computed yet) falls back to the raw
//! `end - start` span so the report keeps working during the backfill.
//!
//! This is still not The Record. The 14-day platform total only includes
//! classified platforms, with no synthetic sleep and no untracked fill, so it is
//! not a 24h claim; The Record is the canonical per-day tracked/untracked 24h
//! ledger.
//!
//! # A fixed slug grammar
//!
//! Classification is by the leaf category's **slug** — never its UUID, title,
//! or calendar summary. `movies` → series, `gaming` → gaming,
//! `social-media-youtube` → social, and `social` + a WhatsApp title →
//! messaging. These four slugs are a fixed personal grammar: renaming a slug
//! silently empties that group, and that trade is accepted here.
//!
//! # Layout
//!
//! * [`assemble`] — the pure fold: events and categories in,
//!   [`ConsumptionReport`] out.
//! * [`service`] — the async entry point the Worker calls.

pub mod assemble;
pub mod service;

#[cfg(test)]
mod tests;

pub use assemble::{
    assemble_consumption, ConsumptionGroupTotal, ConsumptionReport, ConsumptionRow,
};
pub use service::consumption_report;
