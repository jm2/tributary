//! Internet Radio — Radio-Browser API integration and custom stations.
//!
//! Provides access to the [Radio-Browser](https://www.radio-browser.info/)
//! community database of internet radio stations. Supports top-clicked,
//! top-voted, and geo-located ("Stations Near Me") station lists, plus the
//! user's own saved stations ("My Stations"), whose station playlists are
//! resolved at play time by a hardened parser.

pub mod adapter;
mod api;
mod client;
mod geo;
pub mod playlist;
pub mod resolve;
pub mod stations;
