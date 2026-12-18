// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test helpers for proptest support in reporter types.

use crate::{
    config::{
        core::ConfigIdentifier,
        elements::{CustomTestGroup, TestGroup},
        scripts::ScriptId,
    },
    reporter::events::TestSlotAssignment,
};
use proptest::prelude::*;
use smol_str::SmolStr;

/// Strategy for generating arbitrary `Duration` values.
pub fn arb_duration() -> impl Strategy<Value = std::time::Duration> {
    any::<u64>().prop_map(std::time::Duration::from_millis)
}

/// Strategy for generating arbitrary `SmolStr` values.
pub fn arb_smol_str() -> impl Strategy<Value = SmolStr> {
    any::<String>().prop_map(SmolStr::new)
}

impl Arbitrary for ConfigIdentifier {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        // Generate valid identifiers: start with XID_Start, followed by XID_Continue or hyphens.
        // For simplicity, use ASCII letters and hyphens.
        let regular_identifier = "[a-zA-Z][a-zA-Z0-9-]{0,20}";
        let tool_identifier = "@tool:[a-zA-Z][a-zA-Z0-9-]{0,10}:[a-zA-Z][a-zA-Z0-9-]{0,10}";

        prop_oneof![
            3 => regular_identifier
                .prop_map(|s| ConfigIdentifier::new(s.into()).expect("valid identifier")),
            1 => tool_identifier
                .prop_map(|s| ConfigIdentifier::new(s.into()).expect("valid tool identifier")),
        ]
        .boxed()
    }
}

impl Arbitrary for ScriptId {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        any::<ConfigIdentifier>().prop_map(ScriptId).boxed()
    }
}

/// Creates a `TestSlotAssignment` for the global group with the given slot.
pub fn global_slot_assignment(global_slot: u64) -> TestSlotAssignment {
    TestSlotAssignment {
        global_slot,
        group_slot: None,
        test_group: TestGroup::Global,
    }
}

impl Arbitrary for TestGroup {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        prop_oneof![
            1 => Just(TestGroup::Global),
            3 => any::<ConfigIdentifier>()
                .prop_map(|id| TestGroup::Custom(CustomTestGroup::from_identifier(id))),
        ]
        .boxed()
    }
}

impl Arbitrary for TestSlotAssignment {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        (any::<u64>(), any::<Option<u64>>(), any::<TestGroup>())
            .prop_map(|(global_slot, group_slot, test_group)| TestSlotAssignment {
                global_slot,
                group_slot,
                test_group,
            })
            .boxed()
    }
}
