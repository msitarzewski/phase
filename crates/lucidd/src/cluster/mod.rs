// SPDX-License-Identifier: AGPL-3.0-or-later

//! Trusted-circle slice-quorum clusters.
//!
//! A coordinator serves a model that is too large for one machine by
//! splitting its layers across enrolled helpers. Helpers tell the
//! coordinator how much memory they can give through signed, point-to-point
//! capacity offers ([`offer`]); the coordinator only makes the model
//! available once the offers add up to every slice it needs.
//!
//! Offers never enter the DHT and never change `ModelCapabilities`, so
//! v0.2.0 peers are unaffected: they simply do not speak the
//! `/phase/capacity-offer/1.0.0` protocol and are counted as "update
//! required".

pub mod offer;
pub mod quorum;
