//! Multi-window presentation.
//!
//! Plan 3A turns the v4 catalog into a set of windows this client presents at
//! once. `plan` decides which catalog entries are presented and at what
//! picture size; later modules own a presenter per window.

pub mod app;
pub mod catalog;
pub mod cursors;
pub mod input;
pub mod placement;
pub mod plan;
pub mod presenter;

pub use app::{CatalogEvent, CatalogMode, MultiConfig, MultiWindowApp, Presenter};
pub use catalog::{CatalogConnection, CatalogUpdate, catalog_profile, catalog_update};
pub use cursors::RemoteCursors;
pub use placement::{FocusOwner, PlacementMemory, cascade_position};
pub use plan::{PlanError, WindowPlan, WindowSpec, plan_windows};
pub use presenter::{PresenterSession, presenter_profile, start_presenter_session};
