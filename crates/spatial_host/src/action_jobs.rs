use std::collections::BTreeMap;

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::Value;
use spatial_api::{ActionJobState, ActionJobStatus, TypedEffect};
use spatial_plugin_protocol::{
    ActionExecuteParams, ActionExecuteResult, ActionListResult, ItemKey,
};

const MAX_ACTION_JOBS: usize = 4096;

#[derive(Default)]
pub(crate) struct ActionJobs {
    running: BTreeMap<(String, String), ActionTarget>,
}

struct ActionTarget {
    action_id: String,
    item_keys: Vec<ItemKey>,
}

#[derive(Deserialize)]
pub(crate) struct ActionExecution {
    #[serde(flatten)]
    pub result: ActionExecuteResult,
    pub job_id: Option<String>,
}

#[derive(Deserialize)]
struct ActionStateReply {
    #[serde(flatten)]
    list: ActionListResult,
    #[serde(default)]
    effects: Vec<TypedEffect>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    state: Option<ActionJobState>,
}

impl ActionJobs {
    pub fn prepare(&self, plugin: &str, params: &mut ActionExecuteParams) -> Result<()> {
        if let Some(id) = self.find(plugin, &params.action_id, &params.item_keys) {
            params.job_id = id.to_owned();
        } else {
            if self.running.len() >= MAX_ACTION_JOBS {
                bail!("Too many action jobs");
            }
            params.job_id = crate::token()?;
        }
        Ok(())
    }

    fn find(&self, plugin: &str, action: &str, items: &[ItemKey]) -> Option<&str> {
        self.running.iter().find_map(|((owner, job), params)| {
            (owner == plugin && params.action_id == action && params.item_keys == items)
                .then_some(job.as_str())
        })
    }

    pub fn is_running(&self, plugin: &str, action: &str, items: &[ItemKey]) -> bool {
        self.find(plugin, action, items).is_some()
    }

    pub fn execution(
        &mut self,
        plugin: &str,
        params: ActionExecuteParams,
        value: Value,
    ) -> Result<Value> {
        let mut result: ActionExecuteResult = serde_json::from_value(value)?;
        let effect = result.effects.iter().find_map(|effect| match effect {
            TypedEffect::SetActionState { job_id, state } => Some((job_id, state)),
            _ => None,
        });
        let mut response_id = None;
        if let Some((job_id, state)) = effect {
            self.update(plugin, &params, job_id, state);
            response_id = Some(job_id.clone());
            result.state = Some(state.clone());
        } else if let Some(state) = &result.state {
            self.update(plugin, &params, &params.job_id, state);
            response_id = Some(params.job_id);
        }
        let mut value = serde_json::to_value(result)?;
        value["job_id"] = serde_json::to_value(response_id)?;
        Ok(value)
    }

    fn update(
        &mut self,
        plugin: &str,
        params: &ActionExecuteParams,
        id: &str,
        state: &ActionJobState,
    ) {
        if state.status == ActionJobStatus::Running {
            self.running.insert(
                (plugin.to_owned(), id.to_owned()),
                ActionTarget {
                    action_id: params.action_id.clone(),
                    item_keys: params.item_keys.clone(),
                },
            );
        } else if terminal(state.status) {
            self.remove(plugin, id);
        }
    }

    pub fn for_item(&self, plugin: &str, item: &ItemKey) -> Vec<String> {
        self.running
            .iter()
            .filter(|((owner, _), params)| owner == plugin && params.item_keys.contains(item))
            .map(|((_, job), _)| job.clone())
            .collect()
    }

    pub fn state(&mut self, plugin: &str, observed_jobs: &[String], value: &Value) {
        let Ok(state) = serde_json::from_value::<ActionStateReply>(value.clone()) else {
            return;
        };
        for effect in &state.effects {
            if let TypedEffect::SetActionState { job_id, state } = effect {
                if terminal(state.status) {
                    self.remove(plugin, job_id);
                }
            }
        }
        if let Some(job_state) = state.state {
            if terminal(job_state.status) {
                let job = state.job_id.as_ref().or(match observed_jobs {
                    [job] => Some(job),
                    _ => None,
                });
                if let Some(job) = job {
                    self.remove(plugin, job);
                }
            }
        } else if state.effects.is_empty() {
            // Older workers report per-item job state through the action descriptor.
            // A result value on a re-enabled action indicates the job has ended.
            for id in observed_jobs {
                let key = (plugin.to_owned(), id.clone());
                if self.running.get(&key).is_some_and(|params| {
                    params.item_keys.len() == 1
                        && state.list.actions.iter().any(|action| {
                            action.id == params.action_id
                                && !action.disabled
                                && action.value.is_some()
                        })
                }) {
                    self.running.remove(&key);
                }
            }
        }
    }

    pub fn owner(&self, id: &str) -> Result<String> {
        let mut owners = self.running.keys().filter(|(_, job)| job == id);
        let Some((plugin, _)) = owners.next() else {
            bail!("Unknown action job");
        };
        if owners.next().is_some() {
            bail!("Ambiguous action job");
        }
        Ok(plugin.clone())
    }

    pub fn contains(&self, plugin: &str, id: &str) -> bool {
        self.running
            .contains_key(&(plugin.to_owned(), id.to_owned()))
    }

    pub fn remove(&mut self, plugin: &str, id: &str) {
        self.running.remove(&(plugin.to_owned(), id.to_owned()));
    }

    pub fn reset(&mut self, plugin: &str) {
        self.running.retain(|(owner, _), _| owner != plugin);
    }
}

fn terminal(status: ActionJobStatus) -> bool {
    matches!(
        status,
        ActionJobStatus::Completed | ActionJobStatus::Failed | ActionJobStatus::Cancelled
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params() -> ActionExecuteParams {
        serde_json::from_value(json!({
            "action_id": "save", "job_id": "", "item_keys": ["fixture:one"]
        }))
        .unwrap()
    }

    #[test]
    fn already_running_returns_the_worker_job_and_reuses_it_on_later_dispatch() {
        let plugin = "builtin:fixture";
        let mut jobs = ActionJobs::default();
        let mut first = params();
        jobs.prepare(plugin, &mut first).unwrap();
        let accepted = json!({
            "effects": [{"kind": "set_action_state", "job_id": "J1", "state": {"status": "running"}}]
        });
        assert_eq!(
            jobs.execution(plugin, first, accepted.clone()).unwrap()["job_id"],
            "J1"
        );

        let mut duplicate = params();
        jobs.prepare(plugin, &mut duplicate).unwrap();
        assert_eq!(duplicate.job_id, "J1");
        assert_eq!(
            jobs.execution(plugin, duplicate, accepted).unwrap()["job_id"],
            "J1"
        );
        assert_eq!(jobs.running.len(), 1);
    }

    #[test]
    fn terminal_execute_and_state_replies_remove_running_jobs() {
        let plugin = "builtin:fixture";
        for status in ["completed", "failed", "cancelled"] {
            for method in ["execute", "state_effect", "state"] {
                let mut jobs = ActionJobs::default();
                let mut params = params();
                params.job_id = "J1".into();
                jobs.execution(
                    plugin,
                    params.clone(),
                    json!({"state": {"status": "running"}}),
                )
                .unwrap();
                let reply = json!({
                    "effects": [{"kind": "set_action_state", "job_id": "J1", "state": {"status": status}}]
                });
                match method {
                    "execute" => {
                        assert_eq!(
                            jobs.execution(plugin, params, reply).unwrap()["job_id"],
                            "J1"
                        );
                    }
                    "state_effect" => jobs.state(plugin, &["J1".into()], &reply),
                    _ => jobs.state(
                        plugin,
                        &["J1".into()],
                        &json!({"state": {"status": status}}),
                    ),
                }
                assert!(jobs.running.is_empty());
            }
        }
    }

    #[test]
    fn a_terminal_legacy_descriptor_removes_the_job_for_its_own_item() {
        let plugin = "builtin:fixture";
        let mut jobs = ActionJobs::default();
        let mut first = params();
        first.job_id = "J1".into();
        let mut second = first.clone();
        second.job_id = "J2".into();
        second.item_keys = vec![ItemKey::parse("fixture:two").unwrap()];
        for params in [first.clone(), second] {
            jobs.execution(plugin, params, json!({"state": {"status": "running"}}))
                .unwrap();
        }
        jobs.state(plugin, &jobs.for_item(plugin, &first.item_keys[0]), &json!({
            "actions": [{"id": "save", "label": "Open saved file", "plugin_id": plugin, "value": "saved.mp4"}]
        }));
        assert!(jobs.owner("J1").is_err());
        assert_eq!(jobs.owner("J2").unwrap(), plugin);
    }
}
