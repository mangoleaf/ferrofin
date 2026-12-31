//! `UserDataSaved`: tells the plugins what a user watched, rated or marked.

use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use ferrofin_model::entities::UserDataSaveReason;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{UserDataManager, UserDataSaveListener};
use ferrofin_traits::plugins::PluginManager;

use crate::{LoadedPlugin, USER_DATA_SAVED};

/// Sends each save of a user's item data to the plugins that may have it.
pub(crate) struct WatchStateListener {
    /// The plugins that may receive the event.
    pub(crate) plugins: Vec<Arc<LoadedPlugin>>,
    pub(crate) plugin_manager: Arc<dyn PluginManager>,
    pub(crate) user_data: Arc<dyn UserDataManager>,
    /// Held while one save is read and sent: the events keep the order of the
    /// saves, and a mark on a whole series reads one row at a time.
    pub(crate) turn: tokio::sync::Mutex<()>,
}

#[async_trait]
impl UserDataSaveListener for WatchStateListener {
    async fn user_data_saved(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reason: UserDataSaveReason,
    ) -> Result<(), ServiceError> {
        // The save calls this on its own thread, and a plugin's
        // `set-user-data` saves on the plugin's: that one is left out, or it
        // could answer its own writes forever.
        let others: Vec<_> = self
            .plugins
            .iter()
            .filter(|plugin| !plugin.runtime.is_dead() && !plugin.runtime.is_this_thread())
            .collect();
        if others.is_empty() {
            return Ok(());
        }
        let _turn = self.turn.lock().await;
        let mut receivers = Vec::new();
        for plugin in others {
            if let (true, config) = plugin.event_state(self.plugin_manager.as_ref()).await {
                receivers.push((plugin, config));
            }
        }
        if receivers.is_empty() {
            return Ok(());
        }
        let Some(saved) = self.user_data.get_user_data_dto(item_id, user_id).await? else {
            return Ok(());
        };
        let payload = serde_json::json!({
            "UserId": user_id,
            "ItemId": item_id,
            "Reason": reason,
            "Played": saved.played,
            "PlayCount": saved.play_count,
            "PlaybackPositionTicks": saved.playback_position_ticks,
            "LastPlayedDate": saved.last_played_date,
            "IsFavorite": saved.is_favorite,
            "Likes": saved.likes,
        })
        .to_string();
        for (plugin, config) in receivers {
            plugin
                .runtime
                .deliver_event(USER_DATA_SAVED, &payload, config);
        }
        Ok(())
    }

    fn hears_progress(&self) -> bool {
        false
    }
}
