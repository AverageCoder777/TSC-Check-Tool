//! Serz conversion and asset-reference checks.

mod analysis_cache;
mod checker;
mod fuzzy;
mod reference;
mod preload;
pub(crate) use preload::add_missing_products;
mod replacement_progress;
pub(crate) use replacement_progress::*;
mod replacement;
mod resolver;
mod scanner;
mod serz;
mod transaction;
mod types;
mod umlaut;
mod xml_reference;

pub(crate) mod ap_picker_controller;
pub(crate) mod editor_duplicates;
pub(crate) mod editor_duplicates_controller;
pub(crate) mod geo_hardlink;
pub(crate) mod geo_hardlink_controller;
pub(crate) mod inventory_controller;
pub(crate) mod inventory_ui;
pub(crate) mod missing_assets_controller;

pub(crate) use analysis_cache::*;
pub(crate) use checker::*;
pub(crate) use replacement::*;
pub(crate) use scanner::*;
pub(crate) use serz::*;
pub(crate) use transaction::*;
pub(crate) use types::*;
pub(crate) use umlaut::*;
pub(crate) use xml_reference::*;

#[cfg(test)]
#[path = "../tests/assets.rs"]
pub(crate) mod tests;
