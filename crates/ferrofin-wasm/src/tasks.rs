//! The scheduled tasks a plugin contributes: the schedule each starts with,
//! and the steps a long one runs in.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_model::dto::DayOfWeek;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::tasks::{ScheduledTask, TaskProgress};
use ferrofin_util::ticks::TICKS_PER_MINUTE;
use tracing::{info, warn};

use crate::LoadedPlugin;
use crate::bindings::types;

/// The most default triggers one task may come with.
const TRIGGERS_MAX: usize = 5;
/// The shortest interval a plugin may start its own task at, in minutes. An
/// administrator may choose a shorter one.
const INTERVAL_MIN_MINUTES: u32 = 15;
/// The times of day there are, in minutes after midnight.
const MINUTES_PER_DAY: u32 = 24 * 60;
/// The longest cursor one step may hand to the next, in bytes.
const CURSOR_MAX: usize = 64 * 1024;
/// How many steps in a row may repeat both the cursor and the percentage
/// before the run is ended: a task that goes nowhere would never end.
const UNMOVED_STEPS_MAX: u32 = 100;

/// One of a plugin's tasks, as the scheduler sees it.
pub(crate) struct WasmTask {
    /// Registry key: `wasm-{plugin-uuid}-{task-id}` (stable across restarts).
    key: String,
    plugin: Arc<LoadedPlugin>,
    task: types::TaskDescriptor,
    /// The task's own schedule, checked: what runs until an administrator
    /// saves another one.
    default_triggers: Vec<TaskTriggerInfo>,
    plugin_manager: Arc<dyn PluginManager>,
}

impl WasmTask {
    /// The adapter for `task`, one of `plugin`'s.
    pub(crate) fn new(
        plugin: &Arc<LoadedPlugin>,
        task: &types::TaskDescriptor,
        plugin_manager: &Arc<dyn PluginManager>,
    ) -> Self {
        Self {
            key: format!("wasm-{}-{}", plugin.descriptor.id, task.id),
            default_triggers: default_triggers(&plugin.descriptor.name, task),
            plugin: Arc::clone(plugin),
            task: task.clone(),
            plugin_manager: Arc::clone(plugin_manager),
        }
    }

    /// Whether the plugin is enabled. Asked before each step, as every
    /// Tier-1a extension task asks before its run.
    async fn enabled(&self) -> Result<bool, ServiceError> {
        let plugin = self
            .plugin_manager
            .get_plugin(self.plugin.descriptor.id)
            .await?;
        Ok(plugin.is_some_and(|plugin| plugin.enabled))
    }
}

/// The schedule `task` comes with, as the scheduler takes it. What is refused
/// is logged: the plugin is loaded once per start, so once.
fn default_triggers(plugin: &str, task: &types::TaskDescriptor) -> Vec<TaskTriggerInfo> {
    let offered = &task.default_triggers;
    if offered.len() > TRIGGERS_MAX {
        warn!(
            plugin,
            task = task.name,
            offered = offered.len(),
            kept = TRIGGERS_MAX,
            "wasm plugin task has too many default triggers; the rest are left out"
        );
    }
    let at = |type_, minute: u32| {
        if minute >= MINUTES_PER_DAY {
            warn!(
                plugin,
                task = task.name,
                minute,
                "wasm plugin task has a default trigger at a minute no day has; it is left out"
            );
            return None;
        }
        Some(TaskTriggerInfo {
            type_,
            time_of_day_ticks: Some(i64::from(minute) * TICKS_PER_MINUTE),
            ..TaskTriggerInfo::default()
        })
    };
    offered
        .iter()
        .take(TRIGGERS_MAX)
        .filter_map(|trigger| match *trigger {
            types::TaskTrigger::Interval(minutes) => {
                if minutes < INTERVAL_MIN_MINUTES {
                    warn!(
                        plugin,
                        task = task.name,
                        minutes,
                        raised_to = INTERVAL_MIN_MINUTES,
                        "wasm plugin task has too short a default interval; it is raised"
                    );
                }
                let minutes = i64::from(minutes.max(INTERVAL_MIN_MINUTES));
                Some(TaskTriggerInfo {
                    type_: TaskTriggerInfoType::IntervalTrigger,
                    interval_ticks: Some(minutes * TICKS_PER_MINUTE),
                    ..TaskTriggerInfo::default()
                })
            }
            types::TaskTrigger::Daily(minute) => at(TaskTriggerInfoType::DailyTrigger, minute),
            types::TaskTrigger::Weekly(time) => at(TaskTriggerInfoType::WeeklyTrigger, time.minute)
                .map(|trigger| TaskTriggerInfo {
                    day_of_week: Some(day_of_week(time.day)),
                    ..trigger
                }),
            types::TaskTrigger::Startup => Some(TaskTriggerInfo {
                type_: TaskTriggerInfoType::StartupTrigger,
                ..TaskTriggerInfo::default()
            }),
        })
        .collect()
}

fn day_of_week(day: types::Weekday) -> DayOfWeek {
    match day {
        types::Weekday::Sunday => DayOfWeek::Sunday,
        types::Weekday::Monday => DayOfWeek::Monday,
        types::Weekday::Tuesday => DayOfWeek::Tuesday,
        types::Weekday::Wednesday => DayOfWeek::Wednesday,
        types::Weekday::Thursday => DayOfWeek::Thursday,
        types::Weekday::Friday => DayOfWeek::Friday,
        types::Weekday::Saturday => DayOfWeek::Saturday,
    }
}

/// A step's percentage as the dashboard gets it, or `None` for no number.
fn shown(percent: f32) -> Option<f64> {
    percent
        .is_finite()
        .then(|| f64::from(percent.clamp(0.0, 100.0)))
}

#[async_trait]
impl ScheduledTask for WasmTask {
    fn key(&self) -> &str {
        &self.key
    }

    fn name(&self) -> &str {
        &self.task.name
    }

    fn description(&self) -> &str {
        &self.task.description
    }

    fn category(&self) -> &str {
        &self.task.category
    }

    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        self.default_triggers.clone()
    }

    /// Calls the plugin until it says that the task is done. Each step is
    /// queued behind what the plugin was asked meanwhile, so its pages and
    /// events do not wait for the whole task.
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let mut last: Option<types::TaskContinuation> = None;
        let mut unmoved = 0;
        loop {
            if !self.enabled().await? {
                info!(
                    plugin = self.plugin.descriptor.name,
                    task = self.task.name,
                    "wasm plugin task not run on: its plugin is disabled"
                );
                if last.is_some() {
                    progress.stopped();
                }
                return Ok(());
            }
            let config = self
                .plugin_manager
                .get_plugin_configuration(self.plugin.descriptor.id)
                .await
                .map_or_else(
                    |_| String::from("{}"),
                    |bytes| String::from_utf8_lossy(&bytes).into_owned(),
                );
            let cursor = last.as_ref().map(|step| step.cursor.clone());
            // A stop ends the wait for this call: one still queued is then not
            // made, one in progress goes on to its end.
            let call = self
                .plugin
                .runtime
                .run_task(self.task.id.clone(), cursor, config);
            let Some(answer) = progress.cancel_token().unless_cancelled(call).await else {
                progress.stopped();
                return Ok(());
            };
            let next = match answer.map_err(ServiceError::backend)? {
                types::TaskStep::Done => return Ok(()),
                types::TaskStep::More(next) => next,
            };
            if next.cursor.len() > CURSOR_MAX {
                return Err(ServiceError::backend(format!(
                    "the task's cursor exceeds {} KiB",
                    CURSOR_MAX / 1024
                )));
            }
            if let Some(percent) = shown(next.percent) {
                progress.report(percent);
            }
            let moved = last.as_ref().is_none_or(|last| {
                last.cursor != next.cursor || last.percent.to_bits() != next.percent.to_bits()
            });
            unmoved = if moved { 0 } else { unmoved + 1 };
            if unmoved == UNMOVED_STEPS_MAX {
                return Err(ServiceError::backend(format!(
                    "the task did not move on in {UNMOVED_STEPS_MAX} steps"
                )));
            }
            last = Some(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(default_triggers: Vec<types::TaskTrigger>) -> types::TaskDescriptor {
        types::TaskDescriptor {
            id: "sync".to_owned(),
            name: "Sync".to_owned(),
            description: String::new(),
            category: String::new(),
            default_triggers,
        }
    }

    #[test]
    fn a_default_schedule_is_what_the_scheduler_takes() {
        let weekly = types::WeeklyTime {
            day: types::Weekday::Friday,
            minute: 90,
        };
        let triggers = default_triggers(
            "Test",
            &task(vec![
                types::TaskTrigger::Interval(20),
                types::TaskTrigger::Daily(1439),
                types::TaskTrigger::Weekly(weekly),
                types::TaskTrigger::Startup,
            ]),
        );
        let trigger = |type_| TaskTriggerInfo {
            type_,
            ..TaskTriggerInfo::default()
        };
        assert_eq!(
            triggers,
            [
                TaskTriggerInfo {
                    interval_ticks: Some(20 * TICKS_PER_MINUTE),
                    ..trigger(TaskTriggerInfoType::IntervalTrigger)
                },
                TaskTriggerInfo {
                    time_of_day_ticks: Some(1439 * TICKS_PER_MINUTE),
                    ..trigger(TaskTriggerInfoType::DailyTrigger)
                },
                TaskTriggerInfo {
                    time_of_day_ticks: Some(90 * TICKS_PER_MINUTE),
                    day_of_week: Some(DayOfWeek::Friday),
                    ..trigger(TaskTriggerInfoType::WeeklyTrigger)
                },
                trigger(TaskTriggerInfoType::StartupTrigger),
            ]
        );
    }

    #[test]
    fn only_a_percentage_is_shown() {
        assert_eq!(shown(62.5), Some(62.5));
        assert_eq!(shown(-1.0), Some(0.0));
        assert_eq!(shown(250.0), Some(100.0));
        assert_eq!(shown(f32::NAN), None);
        assert_eq!(shown(f32::INFINITY), None);
    }

    #[test]
    fn a_default_schedule_is_held_to_its_limits() {
        // Raised to the shortest interval, and at most five.
        let short = default_triggers("Test", &task(vec![types::TaskTrigger::Interval(0); 7]));
        assert_eq!(short.len(), TRIGGERS_MAX);
        assert_eq!(short[0].interval_ticks, Some(15 * TICKS_PER_MINUTE));
        let longest = default_triggers("Test", &task(vec![types::TaskTrigger::Interval(u32::MAX)]));
        assert!(longest[0].interval_ticks > Some(0));

        let late = types::WeeklyTime {
            day: types::Weekday::Sunday,
            minute: 1440,
        };
        let none = default_triggers(
            "Test",
            &task(vec![
                types::TaskTrigger::Daily(1440),
                types::TaskTrigger::Weekly(late),
            ]),
        );
        assert_eq!(none, []);
    }
}
