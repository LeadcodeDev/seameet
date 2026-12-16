use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use tokio::sync::{mpsc, oneshot};

use super::finalize::finalize_from_key;
use super::key::{manifest_key, recording_prefix, ObjectKey};
use super::manifest::Manifest;
use super::recovery::{self, Pass};
use super::sink::{RecordingSink, SinkError};
use super::supervisor::{self, Context, Recording, Requester, StopRequest};
use super::RecordingError;
use crate::domain::{ParticipantId, RecordingId};
use crate::signaling::message::RecordingStopReason;
use crate::signaling::recording::{RecordingAction, RecordingRequest};

pub(crate) type Reply<T> = oneshot::Sender<Result<T, RecordingError>>;

pub(crate) enum Command {
    Start {
        room_id: String,
        reply: Reply<RecordingId>,
    },
    Stop {
        room_id: String,
        reply: Reply<RecordingId>,
    },
    Finalize {
        key: ObjectKey,
        reply: Reply<Manifest>,
    },
    Finalized {
        key: ObjectKey,
    },
    List {
        reply: Reply<Vec<Manifest>>,
    },
    Delete {
        id: RecordingId,
        reply: Reply<()>,
    },
    Recover {
        reply: Reply<Pass>,
    },
    Recheck {
        recent: Vec<Manifest>,
        reply: Reply<Vec<Manifest>>,
    },
    Released {
        room_id: String,
        id: RecordingId,
    },
    Ended {
        room_id: String,
        id: RecordingId,
    },
    Shutdown {
        done: oneshot::Sender<()>,
    },
}

struct Active {
    id: RecordingId,
    stop: Option<oneshot::Sender<StopRequest>>,
}

struct Controller<S: RecordingSink> {
    ctx: Arc<Context<S>>,
    active: HashMap<String, Active>,
    live: HashMap<RecordingId, String>,
    finalizing: HashSet<ObjectKey>,
    closing: bool,
    drained: Vec<oneshot::Sender<()>>,
}

pub(crate) async fn run<S: RecordingSink>(
    ctx: Arc<Context<S>>,
    mut commands: mpsc::Receiver<Command>,
    mut requests: mpsc::Receiver<RecordingRequest>,
    pending: Option<mpsc::Sender<RecordingRequest>>,
) {
    if let Some(tx) = pending {
        ctx.state.write().await.set_recording_requests(tx);
    }
    let mut controller = Controller {
        ctx,
        active: HashMap::new(),
        live: HashMap::new(),
        finalizing: HashSet::new(),
        closing: false,
        drained: Vec::new(),
    };
    loop {
        tokio::select! {
            Some(command) = commands.recv() => controller.on_command(command),
            Some(request) = requests.recv() => controller.on_request(request).await,
            else => return,
        }
        if controller.drained() {
            return;
        }
    }
}

impl<S: RecordingSink> Controller<S> {
    fn on_command(&mut self, command: Command) {
        match command {
            Command::Start { room_id, reply } => {
                if let Err((error, Requester::Api(reply))) =
                    self.start(room_id, Requester::Api(reply))
                {
                    let _ = reply.send(Err(error));
                }
            }
            Command::Stop { room_id, reply } => {
                if let Err((error, Some(reply))) = self.stop(&room_id, Some(reply)) {
                    let _ = reply.send(Err(error));
                }
            }
            Command::Finalize { key, reply } => self.finalize(key, reply),
            Command::Finalized { key } => {
                self.finalizing.remove(&key);
                self.notify_drained();
            }
            Command::List { reply } => {
                let sink = Arc::clone(&self.ctx.sink);
                tokio::spawn(async move {
                    let _ = reply.send(list(&*sink).await.map_err(RecordingError::from));
                });
            }
            Command::Delete { id, reply } => self.delete(id, reply),
            Command::Recover { reply } => {
                let sink = Arc::clone(&self.ctx.sink);
                let instance = self.ctx.instance;
                let commands = self.ctx.commands.clone();
                tokio::spawn(async move {
                    let pass = recovery::pass(&*sink, instance, &commands, SystemTime::now()).await;
                    let _ = reply.send(pass.map_err(RecordingError::from));
                });
            }
            Command::Recheck { recent, reply } => {
                let sink = Arc::clone(&self.ctx.sink);
                let commands = self.ctx.commands.clone();
                tokio::spawn(async move {
                    let _ = reply.send(Ok(recovery::recheck(&*sink, &commands, recent).await));
                });
            }
            Command::Released { room_id, id } => self.release(&room_id, id),
            Command::Ended { room_id, id } => {
                self.live.remove(&id);
                self.release(&room_id, id);
                self.notify_drained();
            }
            Command::Shutdown { done } => self.shutdown(done),
        }
    }

    fn shutdown(&mut self, done: oneshot::Sender<()>) {
        self.closing = true;
        for active in self.active.values_mut() {
            if let Some(stop) = active.stop.take() {
                let _ = stop.send(StopRequest {
                    reason: RecordingStopReason::Stopped,
                    reply: None,
                });
            }
        }
        self.drained.push(done);
        self.notify_drained();
    }

    fn drained(&self) -> bool {
        self.closing && self.live.is_empty() && self.finalizing.is_empty()
    }

    fn notify_drained(&mut self) {
        if self.drained() {
            for done in self.drained.drain(..) {
                let _ = done.send(());
            }
        }
    }

    async fn on_request(&mut self, request: RecordingRequest) {
        let RecordingRequest {
            room_id,
            by,
            action,
            ..
        } = request;
        let refused = match action {
            RecordingAction::Start => {
                self.start(room_id, Requester::Host(by))
                    .err()
                    .map(|(error, _)| match error {
                        RecordingError::AlreadyRecording(_) => {
                            (409, "recording: already recording")
                        }
                        _ => (503, "recording: the recorder has stopped"),
                    })
            }
            RecordingAction::Stop => self
                .stop(&room_id, None)
                .err()
                .map(|_| (404, "recording: not recording")),
        };
        if let Some((code, message)) = refused {
            self.refuse(by, code, message).await;
        }
    }

    async fn refuse(&self, by: ParticipantId, code: u16, message: &str) {
        self.ctx
            .state
            .read()
            .await
            .send_error_to(&by, code, message);
    }

    fn release(&mut self, room_id: &str, id: RecordingId) {
        if self.active.get(room_id).is_some_and(|a| a.id == id) {
            self.active.remove(room_id);
        }
    }

    fn start(
        &mut self,
        room_id: String,
        requester: Requester,
    ) -> Result<(), (RecordingError, Requester)> {
        if self.closing {
            return Err((RecordingError::Stopped, requester));
        }
        if self.active.contains_key(&room_id) {
            return Err((RecordingError::AlreadyRecording(room_id), requester));
        }
        let id = RecordingId::random();
        let (stop, stopped) = oneshot::channel();
        self.active.insert(
            room_id.clone(),
            Active {
                id,
                stop: Some(stop),
            },
        );
        self.live.insert(id, room_id.clone());
        tokio::spawn(supervisor::run(
            Arc::clone(&self.ctx),
            Recording {
                room_id,
                id,
                requester,
                stop: stopped,
            },
        ));
        Ok(())
    }

    fn stop(
        &mut self,
        room_id: &str,
        reply: Option<Reply<RecordingId>>,
    ) -> Result<(), (RecordingError, Option<Reply<RecordingId>>)> {
        let not_recording = || RecordingError::NotRecording(room_id.to_owned());
        let Some(stop) = self.active.get_mut(room_id).and_then(|a| a.stop.take()) else {
            return Err((not_recording(), reply));
        };
        let request = StopRequest {
            reason: RecordingStopReason::Stopped,
            reply,
        };
        stop.send(request)
            .map_err(|request| (not_recording(), request.reply))
    }

    fn claim<T>(&mut self, key: &ObjectKey, reply: Reply<T>) -> Option<Reply<T>> {
        let refused = if let Some(room_id) = self
            .live
            .iter()
            .find_map(|(id, room_id)| (manifest_key(*id) == *key).then_some(room_id))
        {
            RecordingError::AlreadyRecording(room_id.clone())
        } else if self.closing {
            RecordingError::Stopped
        } else if !self.finalizing.insert(key.clone()) {
            RecordingError::Busy(key.clone())
        } else {
            return Some(reply);
        };
        let _ = reply.send(Err(refused));
        None
    }

    fn finalize(&mut self, key: ObjectKey, reply: Reply<Manifest>) {
        let Some(reply) = self.claim(&key, reply) else {
            return;
        };
        let sink = Arc::clone(&self.ctx.sink);
        let instance = self.ctx.instance;
        let commands = self.ctx.commands.clone();
        let target = key.clone();
        tokio::spawn(async move {
            let job =
                tokio::spawn(async move { finalize_from_key(&*sink, instance, &target).await });
            let result = match job.await {
                Ok(result) => result.map_err(RecordingError::from),
                Err(_) => Err(RecordingError::Stopped),
            };
            let _ = commands.send(Command::Finalized { key }).await;
            let _ = reply.send(result);
        });
    }

    fn delete(&mut self, id: RecordingId, reply: Reply<()>) {
        let key = manifest_key(id);
        let Some(reply) = self.claim(&key, reply) else {
            return;
        };
        let sink = Arc::clone(&self.ctx.sink);
        let commands = self.ctx.commands.clone();
        tokio::spawn(async move {
            let job = tokio::spawn(async move { sink.delete_prefix(&recording_prefix(id)).await });
            let result = match job.await {
                Ok(result) => result.map_err(RecordingError::from),
                Err(_) => Err(RecordingError::Stopped),
            };
            let _ = commands.send(Command::Finalized { key }).await;
            let _ = reply.send(result);
        });
    }
}

pub(crate) async fn list<S: RecordingSink>(sink: &S) -> Result<Vec<Manifest>, SinkError> {
    let mut manifests = Vec::new();
    for prefix in sink.list_prefixes().await? {
        let Ok(key) = ObjectKey::new(&format!("{prefix}/manifest.json")) else {
            continue;
        };
        let bytes = match sink.get(&key).await {
            Ok(bytes) => bytes,
            Err(SinkError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        if let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) {
            if manifest_key(manifest.recording_id) == key {
                manifests.push(manifest);
            }
        }
    }
    manifests.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    Ok(manifests)
}
