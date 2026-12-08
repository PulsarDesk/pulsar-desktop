//! The couch's connection indicator: the relay link's recent round trips (heartbeat → ack,
//! measured in pulsar-core), how many heartbeats it answered, and the data this app moved.

use std::sync::Arc;

use tauri::State;

use crate::state::AppState;

#[derive(serde::Serialize)]
pub(crate) struct RelayLink {
	/// A node is up (registered or registering with the relay).
	online: bool,
	#[serde(flatten)]
	stats: pulsar_core::connection::RelayStats,
	/// Data used since the app started (all, and the relayed part).
	#[serde(flatten)]
	traffic: pulsar_core::connection::Traffic,
}

/// `probe` = also send a measuring heartbeat now (the live graph while the panel is open;
/// pulsar-core caps it at one a second).
#[tauri::command]
pub(crate) async fn relay_link(state: State<'_, AppState>, probe: bool) -> Result<RelayLink, String> {
	let node: Option<Arc<pulsar_core::connection::Node>> = state.node.lock().unwrap().clone();
	let traffic = pulsar_core::connection::traffic();
	let Some(node) = node else {
		return Ok(RelayLink { online: false, stats: Default::default(), traffic });
	};
	if probe {
		node.probe_relay().await;
	}
	Ok(RelayLink { online: true, stats: node.relay_stats(), traffic })
}
