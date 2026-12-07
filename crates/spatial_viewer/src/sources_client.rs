//! Runs the source form's requests against the host: its source schemas,
//! and the validation of a draft before it joins the list.
//!
//! Each call goes out on a thread of its own and its answer is read on a
//! later frame, so a slow host never stalls the window.

use std::collections::VecDeque;

use bevy::{
    prelude::*,
    winit::{EventLoopProxyWrapper, WinitUserEvent},
};
use crossbeam_channel::{bounded, Receiver, TryRecvError};
use spatial_api::{
    ControlValues, SourceValidateRequest, SourceValidateResponse, SourcesSchemasResponse,
    SpatialApiClient,
};
use spatial_viewer_ui::{SourcesForm, SourcesRequest};

use crate::{session_stream::SessionStreamTask, ExplorerScene};

/// What a finished request brings back.
enum Outcome {
    Schemas(Result<SourcesSchemasResponse, String>),
    Validated {
        plugin_id: String,
        sent: ControlValues,
        result: Result<SourceValidateResponse, String>,
    },
}

#[derive(Resource, Default)]
pub(crate) struct SourcesClientTask {
    queue: VecDeque<SourcesRequest>,
    in_flight: Option<Receiver<Outcome>>,
}

fn run(client: SpatialApiClient, request: SourcesRequest) -> Outcome {
    match request {
        SourcesRequest::Schemas => Outcome::Schemas(client.source_schemas()),
        SourcesRequest::Validate { plugin_id, config } => Outcome::Validated {
            result: client.validate_source(&SourceValidateRequest {
                plugin_id: plugin_id.clone(),
                config: config.clone(),
            }),
            plugin_id,
            sent: config,
        },
    }
}

/// Hands the form's requests to the host and its answers back.
pub(crate) fn drive_sources(
    mut form: ResMut<SourcesForm>,
    mut task: ResMut<SourcesClientTask>,
    scene: Res<ExplorerScene>,
    session: Option<Res<SessionStreamTask>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
) {
    let connected = session
        .as_deref()
        .is_some_and(|session| session.connected() && session.supports_dynamic_sources());
    if form.connected() != connected {
        form.set_connected(connected);
    }
    if connected {
        form.request_schemas();
    }
    let requests = form.take_requests();
    if !connected {
        task.queue.clear();
    } else {
        for request in requests {
            if !task.queue.contains(&request) {
                task.queue.push_back(request);
            }
        }
    }

    if let Some(outcome) = &task.in_flight {
        match outcome.try_recv() {
            Ok(outcome) => {
                task.in_flight = None;
                match outcome {
                    Outcome::Schemas(Ok(answer)) => form.show_schemas(answer.schemas),
                    Outcome::Schemas(Err(error)) => form.fail(error),
                    Outcome::Validated {
                        plugin_id,
                        sent,
                        result: Ok(response),
                    } => form.validated(&plugin_id, sent, response),
                    Outcome::Validated {
                        result: Err(error), ..
                    } => form.fail(error),
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                task.in_flight = None;
                form.fail("The source request ended unexpectedly.");
            }
        }
    }

    if task.in_flight.is_none() {
        if let Some(request) = task.queue.pop_front() {
            let client = scene.client.clone();
            let wake = proxy.map(|proxy| (**proxy).clone());
            let (send, outcome) = bounded(1);
            std::thread::spawn(move || {
                let _ = send.send(run(client, request));
                if let Some(wake) = wake {
                    let _ = wake.send_event(WinitUserEvent::WakeUp);
                }
            });
            task.in_flight = Some(outcome);
        }
    }
}
