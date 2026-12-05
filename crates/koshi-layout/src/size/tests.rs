//! Tests for size constraints and weights.

use super::*;

fn assert_size_weight_round_trip(weight: &SizeWeight) {
    let serialized_weight_json = serde_json::to_string(weight).expect("serialize");
    let deserialized_weight: SizeWeight =
        serde_json::from_str(&serialized_weight_json).expect("deserialize");
    assert_eq!(*weight, deserialized_weight);
}

#[test]
fn default_weight_is_one_flex_share() {
    let weight = SizeWeight::default();
    assert_eq!(weight.primary_constraint, SizeConstraint::Flex(1));
    assert_eq!(weight.minimum_cell_count, None);
    assert_eq!(weight.preferred_cell_count, None);
    assert_eq!(weight.resize_offset_parts_per_million, 0);
}

#[test]
fn each_size_constraint_round_trips_as_a_size_weight() {
    let size_constraints = [
        SizeConstraint::Flex(3),
        SizeConstraint::Percent(40),
        SizeConstraint::Fixed(80),
        SizeConstraint::Minimum(10),
        SizeConstraint::Preferred(120),
    ];
    for size_constraint in size_constraints {
        assert_size_weight_round_trip(&SizeWeight {
            primary_constraint: size_constraint,
            minimum_cell_count: None,
            preferred_cell_count: None,
            resize_offset_parts_per_million: 0,
        });
    }
}

#[test]
fn a_size_weight_with_flex_and_overlays_round_trips() {
    assert_size_weight_round_trip(&SizeWeight {
        primary_constraint: SizeConstraint::Flex(2),
        minimum_cell_count: Some(20),
        preferred_cell_count: Some(50),
        resize_offset_parts_per_million: -3,
    });
}

#[test]
fn size_constraint_constructors_accept_valid_values() {
    assert_eq!(
        SizeConstraint::from_flex_weight(1),
        Ok(SizeConstraint::Flex(1))
    );
    assert_eq!(
        SizeConstraint::from_percent(1),
        Ok(SizeConstraint::Percent(1))
    );
    assert_eq!(
        SizeConstraint::from_percent(100),
        Ok(SizeConstraint::Percent(100))
    );
    assert_eq!(
        SizeConstraint::from_fixed_cell_count(80),
        Ok(SizeConstraint::Fixed(80))
    );
}

#[test]
fn size_constraint_constructors_reject_invalid_values() {
    assert_eq!(
        SizeConstraint::from_flex_weight(0),
        Err(ConstraintError::ZeroFlexWeight)
    );
    assert_eq!(
        SizeConstraint::from_percent(0),
        Err(ConstraintError::PercentOutOfRange {
            received_percent: 0
        })
    );
    assert_eq!(
        SizeConstraint::from_percent(101),
        Err(ConstraintError::PercentOutOfRange {
            received_percent: 101,
        })
    );
    assert_eq!(
        SizeConstraint::from_fixed_cell_count(0),
        Err(ConstraintError::ZeroFixedCellCount)
    );
}

#[test]
fn size_constraint_constructors_accept_their_maximum_values() {
    assert_eq!(
        SizeConstraint::from_flex_weight(u32::MAX),
        Ok(SizeConstraint::Flex(u32::MAX))
    );
    assert_eq!(
        SizeConstraint::from_fixed_cell_count(u16::MAX),
        Ok(SizeConstraint::Fixed(u16::MAX))
    );
}

#[test]
fn percent_rejects_its_type_maximum() {
    assert_eq!(
        SizeConstraint::from_percent(u8::MAX),
        Err(ConstraintError::PercentOutOfRange {
            received_percent: u8::MAX,
        })
    );
}

#[test]
fn both_overlays_apply_to_any_primary() {
    let weight = SizeWeight {
        minimum_cell_count: Some(9),
        preferred_cell_count: Some(6),
        ..SizeWeight::from_primary_constraint(SizeConstraint::Percent(40))
    };
    assert_eq!(
        weight,
        SizeWeight {
            primary_constraint: SizeConstraint::Percent(40),
            minimum_cell_count: Some(9),
            preferred_cell_count: Some(6),
            resize_offset_parts_per_million: 0,
        }
    );
}

#[test]
fn constraint_errors_display_their_exact_messages() {
    assert_eq!(
        ConstraintError::ZeroFlexWeight.to_string(),
        "flex weight must be at least 1"
    );
    assert_eq!(
        ConstraintError::PercentOutOfRange {
            received_percent: 101,
        }
        .to_string(),
        "percent must be between 1 and 100, got 101"
    );
    assert_eq!(
        ConstraintError::ZeroFixedCellCount.to_string(),
        "fixed size must be at least one cell"
    );
}

#[test]
fn a_weight_serializes_to_its_exact_json_shape() {
    let weight = SizeWeight {
        primary_constraint: SizeConstraint::Flex(2),
        minimum_cell_count: Some(20),
        preferred_cell_count: None,
        resize_offset_parts_per_million: -3,
    };
    assert_eq!(
        serde_json::to_string(&weight).unwrap(),
        r#"{"primary_constraint":{"Flex":2},"minimum_cell_count":20,"preferred_cell_count":null,"resize_offset_parts_per_million":-3}"#
    );
}

#[test]
fn each_size_constraint_serializes_as_a_tagged_object() {
    assert_eq!(
        serde_json::to_string(&SizeConstraint::Flex(3)).unwrap(),
        r#"{"Flex":3}"#
    );
    assert_eq!(
        serde_json::to_string(&SizeConstraint::Percent(40)).unwrap(),
        r#"{"Percent":40}"#
    );
    assert_eq!(
        serde_json::to_string(&SizeConstraint::Fixed(80)).unwrap(),
        r#"{"Fixed":80}"#
    );
    assert_eq!(
        serde_json::to_string(&SizeConstraint::Minimum(10)).unwrap(),
        r#"{"Minimum":10}"#
    );
    assert_eq!(
        serde_json::to_string(&SizeConstraint::Preferred(120)).unwrap(),
        r#"{"Preferred":120}"#
    );
}

#[test]
fn absent_overlays_deserialize_as_none_and_resize_offset_is_required() {
    let weight: SizeWeight = serde_json::from_str(
        r#"{"primary_constraint":{"Flex":1},"resize_offset_parts_per_million":0}"#,
    )
    .unwrap();
    assert_eq!(weight, SizeWeight::default());

    let deserialization_error =
        serde_json::from_str::<SizeWeight>(r#"{"primary_constraint":{"Flex":1}}"#).unwrap_err();
    assert_eq!(
        deserialization_error.to_string(),
        "missing field `resize_offset_parts_per_million` at line 1 column 33"
    );
}

#[test]
fn deserialization_keeps_out_of_range_values_as_stored() {
    let weight: SizeWeight = serde_json::from_str(
        r#"{"primary_constraint":{"Percent":250},"minimum_cell_count":0,"preferred_cell_count":0,"resize_offset_parts_per_million":0}"#,
    )
    .unwrap();
    assert_eq!(
        weight,
        SizeWeight {
            primary_constraint: SizeConstraint::Percent(250),
            minimum_cell_count: Some(0),
            preferred_cell_count: Some(0),
            resize_offset_parts_per_million: 0,
        }
    );
}

#[test]
fn resize_offset_round_trip_returns_every_cell_count_at_every_axis_length() {
    for available_cell_count in [1, 2, 3, 7, 80, 200, 1000, 65535] {
        for resize_offset_cell_count in
            -i64::from(available_cell_count)..=i64::from(available_cell_count)
        {
            let resize_offset_parts_per_million = compute_resize_offset_parts_per_million(
                resize_offset_cell_count,
                available_cell_count,
            );
            assert_eq!(
                compute_resize_offset_cell_count(
                    resize_offset_parts_per_million,
                    available_cell_count
                ),
                resize_offset_cell_count,
                "{resize_offset_cell_count} cells of {available_cell_count}"
            );
        }
    }
}
