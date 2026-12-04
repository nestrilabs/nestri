//! The windows this client will present, chosen from the host's catalog.
//!
//! A [`WindowPlan`] is the client's own statement of intent: which catalog
//! windows to present and at what picture size. It is deliberately separate
//! from the catalog (which describes the host) and from the presenters (which
//! own connections): a plan can be built, compared and refused before anything
//! is opened.
//!
//! The picture size comes from [`WindowInfo::width`] and [`WindowInfo::height`]
//! and from nowhere else. Zero is `NoPicture`, never a size to substitute: a
//! host that has not committed a buffer cannot be guessed at, and a default
//! would make the negotiated profile disagree with the window it claims to
//! present.

use std::collections::HashSet;

use nesprotocol::v4::control::WindowInfo;
use nesprotocol::v4::ids::WindowId;

/// One window this client will present.
///
/// The size is the catalog's committed picture size, not a display size and
/// not a default. Later stages build the connection profile and the native
/// window from it, so it has to be the host's number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSpec {
    pub id: WindowId,
    pub width: u32,
    pub height: u32,
}

/// The set of windows one client run presents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPlan {
    pub windows: Vec<WindowSpec>,
}

/// Why a selection cannot be presented.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlanError {
    #[error("window {0} is not in the host catalog")]
    UnknownWindow(WindowId),
    #[error("window {0} has no picture size")]
    NoPicture(WindowId),
}

/// `all` presents every open window; otherwise `requested` is the exact list,
/// in the user's order, and every id must be present.
///
/// When `all` is true `requested` is ignored. `all` keeps the catalog's order.
/// An explicit list keeps the user's order and presents a repeated id once:
/// the same window cannot be subscribed twice. An id outside the catalog is
/// [`PlanError::UnknownWindow`] rather than falling back to the host's primary
/// entry, and a window whose width or height is zero is
/// [`PlanError::NoPicture`] rather than a default size.
pub fn plan_windows(
    catalog: &[WindowInfo],
    requested: &[WindowId],
    all: bool,
) -> Result<WindowPlan, PlanError> {
    let selected: Vec<&WindowInfo> = if all {
        catalog.iter().collect()
    } else {
        let mut seen = HashSet::with_capacity(requested.len());
        let mut selected = Vec::with_capacity(requested.len());
        for &id in requested {
            if !seen.insert(id) {
                continue;
            }
            let info = catalog
                .iter()
                .find(|info| info.id == id)
                .ok_or(PlanError::UnknownWindow(id))?;
            selected.push(info);
        }
        selected
    };

    let mut windows = Vec::with_capacity(selected.len());
    for info in selected {
        if info.width == 0 || info.height == 0 {
            return Err(PlanError::NoPicture(info.id));
        }
        windows.push(WindowSpec {
            id: info.id,
            width: info.width,
            height: info.height,
        });
    }
    Ok(WindowPlan { windows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::control::{CaptureSources, WindowRole};

    fn catalog_entry(id: WindowId, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width,
            height,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    /// `--all` is the whole catalog, in the order the host replayed it.
    #[test]
    fn all_selects_every_open_window_in_catalog_order() {
        let catalog = vec![
            catalog_entry(4, 800, 600),
            catalog_entry(2, 1280, 720),
            catalog_entry(9, 1920, 1080),
        ];

        let plan = plan_windows(&catalog, &[], true).expect("the catalog is presentable");

        assert_eq!(
            plan.windows,
            vec![
                WindowSpec {
                    id: 4,
                    width: 800,
                    height: 600
                },
                WindowSpec {
                    id: 2,
                    width: 1280,
                    height: 720
                },
                WindowSpec {
                    id: 9,
                    width: 1920,
                    height: 1080
                },
            ]
        );
    }

    /// Explicit ids are the user's list, not the catalog's order, and a
    /// repeated id presents one window rather than two.
    #[test]
    fn an_explicit_list_keeps_the_users_order() {
        let catalog = vec![
            catalog_entry(1, 1280, 720),
            catalog_entry(2, 1920, 1080),
            catalog_entry(3, 800, 600),
        ];

        let plan = plan_windows(&catalog, &[3, 1, 3], false).expect("every id is catalogued");

        assert_eq!(
            plan.windows,
            vec![
                WindowSpec {
                    id: 3,
                    width: 800,
                    height: 600
                },
                WindowSpec {
                    id: 1,
                    width: 1280,
                    height: 720
                },
            ],
            "user order is preserved and the duplicate is presented once"
        );
    }

    /// An id outside the catalog is refused; it is never replaced by the
    /// host's primary window or by the first catalog entry.
    #[test]
    fn an_unknown_window_is_an_error_not_a_silent_fallback() {
        let catalog = vec![catalog_entry(1, 1280, 720), catalog_entry(2, 1920, 1080)];

        let error = plan_windows(&catalog, &[1, 7], false)
            .expect_err("an uncatalogued id cannot be planned");

        assert_eq!(error, PlanError::UnknownWindow(7));
        assert!(
            error.to_string().contains("window 7"),
            "the refusal names the id: {error}"
        );

        let only_unknown = plan_windows(&catalog, &[7], false)
            .expect_err("an uncatalogued id is never replaced by a catalog entry");
        assert_eq!(only_unknown, PlanError::UnknownWindow(7));
    }

    /// `WindowInfo.width/height` are the picture; zero is not a size to
    /// substitute a default for, under `--windows` or `--all`.
    #[test]
    fn a_window_without_a_picture_is_refused() {
        let catalog = vec![
            catalog_entry(1, 1280, 720),
            catalog_entry(2, 0, 720),
            catalog_entry(3, 1280, 0),
        ];

        assert_eq!(
            plan_windows(&catalog, &[2], false).expect_err("width zero has no picture"),
            PlanError::NoPicture(2)
        );
        assert_eq!(
            plan_windows(&catalog, &[3], false).expect_err("height zero has no picture"),
            PlanError::NoPicture(3)
        );
        assert_eq!(
            plan_windows(&catalog, &[], true).expect_err("--all refuses a window with no picture"),
            PlanError::NoPicture(2)
        );
    }
}
