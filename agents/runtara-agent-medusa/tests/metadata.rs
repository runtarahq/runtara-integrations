// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The agent is what `connector.yaml` lists, named as it names them, bound to
//! its connection type.

#[test]
fn the_agent_lists_its_operations_for_the_connection_type() {
    let info = runtara_agent_medusa::agent_info();
    assert_eq!(info.id, "medusa");
    assert_eq!(info.integration_ids, ["medusa_secret_key"]);
    let ids: Vec<&str> = info.capabilities.iter().map(|c| c.id.as_str()).collect();
    for id in [
        "list-orders",
        "get-order",
        "create-order-fulfillment",
        "create-shipment",
        "update-inventory-level",
        "capture-payment",
    ] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
    }
    // A list is ordered, as a workflow polls for the latest changes.
    let list = info
        .capabilities
        .iter()
        .find(|c| c.id == "list-orders")
        .unwrap();
    assert!(list.inputs.iter().any(|input| input.name == "order"));
}
