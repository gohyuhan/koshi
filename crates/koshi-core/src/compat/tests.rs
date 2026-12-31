//! Tests for the versioned-surface table: that every surface in it follows the
//! rule, that the check catches each way of breaking it, that the table holds
//! exactly the surfaces and numbers it pins, and, on a stable release tag, that
//! every surface records this release as released.

use super::*;

#[test]
fn every_surface_follows_the_version_rule() {
    let version_problems: Vec<String> = SURFACES
        .iter()
        .filter_map(Surface::find_version_problem)
        .collect();

    assert_eq!(version_problems, Vec::<String>::new());
}

/// Every surface's `released_version` is `Some` of its `maximum_version`. Each
/// failing row is `(surface_name, maximum_version, released_version)`. The
/// test fails from the first breaking change of a release cycle until the
/// release commit sets the numbers. `release.yml` runs it with `--ignored` on
/// each `vX.Y.Z` tag.
#[test]
#[ignore = "runs on stable release tags only"]
fn every_surface_records_this_release_as_released() {
    let unrecorded_surfaces: Vec<(&str, u32, Option<u32>)> = SURFACES
        .iter()
        .filter(|surface| surface.released_version != Some(surface.maximum_version))
        .map(|surface| {
            (
                surface.surface_name,
                surface.maximum_version,
                surface.released_version,
            )
        })
        .collect();

    assert_eq!(unrecorded_surfaces, Vec::<(&str, u32, Option<u32>)>::new());
}

#[test]
fn a_floor_above_the_ceiling_is_no_version_at_all() {
    let inverted_surface = Surface {
        surface_name: "sample",
        minimum_version: 3,
        maximum_version: 2,
        released_version: Some(2),
    };

    assert_eq!(
        inverted_surface.find_version_problem(),
        Some(
            "the sample accepts 3 at the lowest and 2 at the highest, which is no version at all"
                .to_string()
        )
    );
}

#[test]
fn a_surface_breaking_both_rules_is_reported_on_its_floor_first() {
    // The floor is above the ceiling, and the ceiling is three steps above the
    // released value. The floor check runs first and names the message.
    let doubly_broken_surface = Surface {
        surface_name: "sample",
        minimum_version: 5,
        maximum_version: 4,
        released_version: Some(1),
    };

    assert_eq!(
        doubly_broken_surface.find_version_problem(),
        Some(
            "the sample accepts 5 at the lowest and 4 at the highest, which is no version at all"
                .to_string()
        )
    );
}

#[test]
fn two_steps_above_the_released_value_is_a_problem() {
    let over_bumped_surface = Surface {
        surface_name: "sample",
        minimum_version: 1,
        maximum_version: 3,
        released_version: Some(1),
    };

    assert_eq!(
        over_bumped_surface.find_version_problem(),
        Some(
            "the sample speaks 3, which is more than one step above the 1 the last release spoke"
                .to_string()
        )
    );
}

#[test]
fn dropping_below_the_released_value_is_a_problem() {
    let regressed_surface = Surface {
        surface_name: "sample",
        minimum_version: 1,
        maximum_version: 1,
        released_version: Some(2),
    };

    assert_eq!(
        regressed_surface.find_version_problem(),
        Some("the sample speaks 1, which is below the 2 the last release spoke".to_string())
    );
}

#[test]
fn one_step_above_the_released_value_is_the_allowed_move() {
    let bumped_once_surface = Surface {
        surface_name: "sample",
        minimum_version: 1,
        maximum_version: 2,
        released_version: Some(1),
    };

    assert_eq!(bumped_once_surface.find_version_problem(), None);
}

#[test]
fn holding_at_the_released_value_is_allowed() {
    let unmoved_surface = Surface {
        surface_name: "sample",
        minimum_version: 2,
        maximum_version: 2,
        released_version: Some(2),
    };

    assert_eq!(unmoved_surface.find_version_problem(), None);
}

#[test]
fn a_surface_no_release_carries_is_checked_on_the_floor_alone() {
    // Any ceiling is allowed; a floor above that ceiling is still no version
    // at all.
    let unreleased_surface = Surface {
        surface_name: "sample",
        minimum_version: 1,
        maximum_version: 9,
        released_version: None,
    };

    assert_eq!(unreleased_surface.find_version_problem(), None);

    let inverted_surface = Surface {
        minimum_version: 4,
        maximum_version: 3,
        ..unreleased_surface
    };

    assert_eq!(
        inverted_surface.find_version_problem(),
        Some(
            "the sample accepts 4 at the lowest and 3 at the highest, which is no version at all"
                .to_string()
        )
    );
}

/// Each row is `(surface_name, minimum_version, maximum_version,
/// released_version)`. `released_version` is the `max` the surface reads in
/// the `v0.7.0` tag, which is the last release; `None` marks a surface that tag
/// does not carry.
#[test]
fn the_table_pins_every_surface_by_name_and_numbers() {
    let surface_versions: Vec<(&str, u32, u32, Option<u32>)> = SURFACES
        .iter()
        .map(|surface| {
            (
                surface.surface_name,
                surface.minimum_version,
                surface.maximum_version,
                surface.released_version,
            )
        })
        .collect();

    assert_eq!(
        surface_versions,
        [
            ("session protocol", 7, 7, Some(6)),
            ("control plane", 3, 4, Some(3)),
            ("supervisor link", 2, 3, Some(3)),
            ("token store format", 1, 3, Some(2)),
            ("remote protocol", 4, 4, Some(3)),
            ("uploads folder format", 1, 1, Some(1)),
            ("invite code format", 1, 1, None),
            ("saved server file format", 1, 3, Some(2)),
            ("remote certificate file format", 1, 2, Some(2)),
            ("remote access record format", 1, 2, Some(2)),
            ("resume file format", 1, 7, Some(6)),
            ("config schema", 1, 3, Some(2)),
            ("endpoint file format", 1, 2, Some(2)),
            ("program file format", 1, 1, Some(1)),
            ("router resume file format", 1, 1, None),
            ("forward port lock file format", 1, 1, None),
            ("router end log format", 1, 1, None),
            ("file service write journal format", 1, 1, None),
            ("session folder state format", 1, 1, None),
        ]
    );
}

#[test]
fn a_floor_raised_above_the_released_value_is_allowed() {
    // Only the ceiling is held to the released value; the floor may move past it.
    let floor_raised_surface = Surface {
        surface_name: "sample",
        minimum_version: 3,
        maximum_version: 3,
        released_version: Some(2),
    };

    assert_eq!(floor_raised_surface.find_version_problem(), None);
}

#[test]
fn a_floor_equal_to_the_ceiling_is_one_version() {
    let single_version_surface = Surface {
        surface_name: "sample",
        minimum_version: 0,
        maximum_version: 0,
        released_version: Some(0),
    };

    assert_eq!(single_version_surface.find_version_problem(), None);
}

#[test]
fn two_steps_above_a_released_zero_is_a_problem() {
    let over_bumped_surface = Surface {
        surface_name: "sample",
        minimum_version: 0,
        maximum_version: 2,
        released_version: Some(0),
    };

    assert_eq!(
        over_bumped_surface.find_version_problem(),
        Some(
            "the sample speaks 2, which is more than one step above the 0 the last release spoke"
                .to_string()
        )
    );
}

#[test]
fn a_ceiling_below_the_released_value_is_reported_before_an_over_bump_can_be() {
    // `maximum_version` 3 is below `released_version` 9. The below check
    // reports it, and the more-than-one-step check never runs.
    let regressed_surface = Surface {
        surface_name: "sample",
        minimum_version: 0,
        maximum_version: 3,
        released_version: Some(9),
    };

    assert_eq!(
        regressed_surface.find_version_problem(),
        Some("the sample speaks 3, which is below the 9 the last release spoke".to_string())
    );
}

#[test]
fn a_released_value_at_the_top_of_the_range_is_held_without_overflow() {
    let maxed_surface = Surface {
        surface_name: "sample",
        minimum_version: u32::MAX,
        maximum_version: u32::MAX,
        released_version: Some(u32::MAX),
    };

    assert_eq!(maxed_surface.find_version_problem(), None);
}
