//! Offline USB bundle builder, upstream syncer, and SHA-256 verifier for Anvil.

pub mod crates;
pub mod error;
pub mod recipe;
pub mod repack;
pub mod usb;

pub use crates::{merge_registry, sync_crates, CratesProjects, CratesSyncOptions, CratesSyncReport, MergeReport};
pub use error::{BundleError, Result};
pub use recipe::{BundleRecipe, CrateSpec, CratesRecipe, RecipeBook, UpstreamArtifact, UpstreamLayout};
pub use usb::{
    init_usb, pack_bundle, sync_usb, verify_usb, BundleVerifyItem, InitUsbReport, PackReport, PackRequest, SyncOptions,
    SyncPlanItem, SyncReport, VerifyUsbReport,
};
