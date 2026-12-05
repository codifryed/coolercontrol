// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::actor::{run_api_actor, ApiActor};
use crate::api::status::{DeviceChannelStatusDto, DeviceStatusDto};
use crate::api::CCError;
use crate::device::{ChannelName, UID};
use crate::repositories::repository::DeviceLock;
use crate::AllDevices;
use anyhow::Result;
use chrono::{DateTime, Local};
use moro_local::Scope;
use std::ops::Deref;
use std::sync::{Arc, LazyLock};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

// possible scheduled update variance (<100ms) + all devices updated avg timespan (~80ms)
static MAX_UPDATE_TIMESTAMP_VARIATION: LazyLock<chrono::Duration> =
    LazyLock::new(|| chrono::Duration::milliseconds(200));

struct StatusActor {
    receiver: mpsc::Receiver<StatusMessage>,
    all_devices: AllDevices,
}

enum StatusMessage {
    All {
        respond_to: oneshot::Sender<Result<Vec<DeviceStatusDto>>>,
    },
    Recent {
        respond_to: oneshot::Sender<Result<Vec<DeviceStatusDto>>>,
    },
    Since {
        since: DateTime<Local>,
        respond_to: oneshot::Sender<Result<Vec<DeviceStatusDto>>>,
    },
    AllDevice {
        device_uid: UID,
        respond_to: oneshot::Sender<Result<DeviceStatusDto>>,
    },
    RecentDevice {
        device_uid: UID,
        respond_to: oneshot::Sender<Result<DeviceStatusDto>>,
    },
    AllDeviceChannel {
        device_uid: UID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<DeviceChannelStatusDto>>,
    },
    RecentDeviceChannel {
        device_uid: UID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<DeviceChannelStatusDto>>,
    },
}

impl StatusActor {
    pub fn new(receiver: mpsc::Receiver<StatusMessage>, all_devices: AllDevices) -> Self {
        Self {
            receiver,
            all_devices,
        }
    }
}

impl ApiActor<StatusMessage> for StatusActor {
    fn name(&self) -> &'static str {
        "StatusActor"
    }

    fn receiver(&mut self) -> &mut mpsc::Receiver<StatusMessage> {
        &mut self.receiver
    }

    // The trait declares this async; a body that happens not to await cannot drop it.
    #[allow(clippy::unused_async_trait_impl)]
    async fn handle_message(&mut self, msg: StatusMessage) {
        match msg {
            StatusMessage::All { respond_to } => {
                let mut all_devices = vec![];
                for device_lock in self.all_devices.values() {
                    all_devices.push(get_all_statuses(device_lock));
                }
                let _ = respond_to.send(Ok(all_devices));
            }
            StatusMessage::Recent { respond_to } => {
                let mut all_devices = vec![];
                for device_lock in self.all_devices.values() {
                    all_devices.push(get_most_recent_status(device_lock));
                }
                let _ = respond_to.send(Ok(all_devices));
            }
            StatusMessage::Since { since, respond_to } => {
                let mut all_devices = vec![];
                for device_lock in self.all_devices.values() {
                    all_devices.push(get_statuses_since(since, device_lock));
                }
                let _ = respond_to.send(Ok(all_devices));
            }
            StatusMessage::AllDevice {
                device_uid,
                respond_to,
            } => {
                for device_lock in self.all_devices.values() {
                    if device_lock.borrow().uid == device_uid {
                        let _ = respond_to.send(Ok(get_all_statuses(device_lock)));
                        return;
                    }
                }
                let _ = respond_to.send(Err(CCError::NotFound {
                    msg: "Device not found".to_string(),
                }
                .into()));
            }
            StatusMessage::RecentDevice {
                device_uid,
                respond_to,
            } => {
                for device_lock in self.all_devices.values() {
                    if device_lock.borrow().uid == device_uid {
                        let _ = respond_to.send(Ok(get_most_recent_status(device_lock)));
                        return;
                    }
                }
                let _ = respond_to.send(Err(CCError::NotFound {
                    msg: "Device not found".to_string(),
                }
                .into()));
            }
            StatusMessage::AllDeviceChannel {
                device_uid,
                channel_name,
                respond_to,
            } => {
                for device_lock in self.all_devices.values() {
                    if device_lock.borrow().uid == device_uid {
                        let _ = respond_to
                            .send(Ok(get_all_statuses_for_channel(device_lock, &channel_name)));
                        return;
                    }
                }
                let _ = respond_to.send(Err(CCError::NotFound {
                    msg: "Device not found".to_string(),
                }
                .into()));
            }
            StatusMessage::RecentDeviceChannel {
                device_uid,
                channel_name,
                respond_to,
            } => {
                for device_lock in self.all_devices.values() {
                    if device_lock.borrow().uid == device_uid {
                        let _ = respond_to.send(Ok(get_most_recent_status_for_channel(
                            device_lock,
                            &channel_name,
                        )));
                        return;
                    }
                }
                let _ = respond_to.send(Err(CCError::NotFound {
                    msg: "Device not found".to_string(),
                }
                .into()));
            }
        }
    }
}

fn get_all_statuses(device_lock: &DeviceLock) -> DeviceStatusDto {
    device_lock.borrow().deref().into()
}

fn get_statuses_since(
    since_timestamp: DateTime<Local>,
    device_lock: &DeviceLock,
) -> DeviceStatusDto {
    let timestamp_limit = since_timestamp + *MAX_UPDATE_TIMESTAMP_VARIATION;
    let device = device_lock.borrow();
    DeviceStatusDto {
        d_type: device.d_type,
        type_index: device.type_index,
        uid: device.uid.clone(),
        status_history: device.snapshot_since(timestamp_limit),
    }
}

fn get_most_recent_status(device_lock: &DeviceLock) -> DeviceStatusDto {
    let device = device_lock.borrow();
    DeviceStatusDto {
        d_type: device.d_type,
        type_index: device.type_index,
        uid: device.uid.clone(),
        status_history: device.snapshot_recent(),
    }
}

fn get_all_statuses_for_channel(
    device_lock: &DeviceLock,
    channel_name: &ChannelName,
) -> DeviceChannelStatusDto {
    DeviceChannelStatusDto {
        status_history: device_lock.borrow().snapshot_name(channel_name),
    }
}

fn get_most_recent_status_for_channel(
    device_lock: &DeviceLock,
    channel_name: &ChannelName,
) -> DeviceChannelStatusDto {
    DeviceChannelStatusDto {
        status_history: device_lock.borrow().snapshot_name_recent(channel_name),
    }
}

#[derive(Clone)]
pub struct StatusHandle {
    sender: mpsc::Sender<StatusMessage>,
    /// Shared, so each SSE subscriber's receive is a reference count instead of a deep copy.
    broadcaster: broadcast::Sender<Arc<[DeviceStatusDto]>>,
    cancel_token: CancellationToken,
}

impl StatusHandle {
    pub fn new<'s>(
        all_devices: AllDevices,
        cancel_token: CancellationToken,
        main_scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(10);
        let (broadcaster, _) = broadcast::channel::<Arc<[DeviceStatusDto]>>(2);
        let actor = StatusActor::new(receiver, all_devices);
        main_scope.spawn(run_api_actor(actor, cancel_token.clone()));
        Self {
            sender,
            broadcaster,
            cancel_token,
        }
    }

    pub async fn all(&self) -> Result<Vec<DeviceStatusDto>> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::All { respond_to: tx };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn recent(&self) -> Result<Vec<DeviceStatusDto>> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::Recent { respond_to: tx };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub fn broadcaster(&self) -> &broadcast::Sender<Arc<[DeviceStatusDto]>> {
        &self.broadcaster
    }

    /// Sends every device's most recent status to the SSE subscribers.
    ///
    /// For the main loop, once a tick, so the devices are read here. The actor is a task on
    /// the same thread: asking it would cost the runtime two more turns a tick, one for the
    /// request and one for the reply, each with an `epoll_wait` that finds nothing.
    pub fn broadcast_status(&self, all_devices: &AllDevices) {
        // only collect statuses if we have listeners:
        if self.broadcaster.receiver_count() == 0 {
            return;
        }
        let recent_status: Arc<[DeviceStatusDto]> =
            all_devices.values().map(get_most_recent_status).collect();
        debug_assert_eq!(recent_status.len(), all_devices.len());
        let _ = self.broadcaster.send(recent_status);
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }

    pub async fn since(&self, since: DateTime<Local>) -> Result<Vec<DeviceStatusDto>> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::Since {
            since,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn all_device(&self, device_uid: UID) -> Result<DeviceStatusDto> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::AllDevice {
            device_uid,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn recent_device(&self, device_uid: UID) -> Result<DeviceStatusDto> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::RecentDevice {
            device_uid,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn all_device_channel(
        &self,
        device_uid: UID,
        channel_name: ChannelName,
    ) -> Result<DeviceChannelStatusDto> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::AllDeviceChannel {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn recent_device_channel(
        &self,
        device_uid: UID,
        channel_name: ChannelName,
    ) -> Result<DeviceChannelStatusDto> {
        let (tx, rx) = oneshot::channel();
        let msg = StatusMessage::RecentDeviceChannel {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }
}

#[cfg(test)]
impl StatusHandle {
    /// A handle whose actor is gone, so every request fails as if the actor had stopped.
    /// For router tests whose requests never reach a handler.
    pub fn detached() -> Self {
        let (sender, _) = mpsc::channel(1);
        let (broadcaster, _) = broadcast::channel(1);
        Self {
            sender,
            broadcaster,
            cancel_token: CancellationToken::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, DeviceInfo, DeviceType};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    /// Goal: a tick's broadcast reaches a subscriber without a turn of the actor. Method:
    /// broadcast before the scope has polled the actor once, and read the channel at once.
    #[test]
    fn a_broadcast_reaches_subscribers_without_the_actor() {
        let device = Device::new(
            "Test Device".to_string(),
            DeviceType::Hwmon,
            1,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        );
        let uid = device.uid.clone();
        let all_devices: AllDevices = Rc::new(HashMap::from([(
            uid.clone(),
            Rc::new(RefCell::new(device)),
        )]));
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let handle =
                    StatusHandle::new(Rc::clone(&all_devices), cancel_token.clone(), main_scope);

                // Nobody listens, so nothing is sent for a later subscriber to find.
                handle.broadcast_status(&all_devices);
                let mut subscriber = handle.broadcaster().subscribe();
                assert!(subscriber.try_recv().is_err());

                handle.broadcast_status(&all_devices);
                let statuses = subscriber.try_recv()?;
                assert_eq!(statuses.len(), 1);
                assert_eq!(statuses[0].uid, uid);
                cancel_token.cancel();
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// `count` devices, each with a history of one temp.
    #[cfg(feature = "gated-tests")]
    fn devices_with_history(count: u8) -> AllDevices {
        use crate::device::{Status, TempStatus};
        let devices = (1..=count).map(|type_index| {
            let mut device = Device::new(
                "Test Device".to_string(),
                DeviceType::Hwmon,
                type_index,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            );
            let status = Status {
                temps: vec![TempStatus {
                    name: "temp1".to_string(),
                    temp: 40.0,
                }],
                ..Default::default()
            };
            device.initialize_status_history_with(status, 1.0);
            (device.uid.clone(), Rc::new(RefCell::new(device)))
        });
        let all_devices: AllDevices = Rc::new(devices.collect());
        assert_eq!(all_devices.len(), usize::from(count));
        all_devices
    }

    /// The allocations of one warm broadcast of `all_devices`, with or without a subscriber.
    #[cfg(feature = "gated-tests")]
    fn warm_broadcast_allocations(all_devices: &AllDevices, subscribed: bool) -> u64 {
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            let allocations = std::cell::Cell::new(u64::MAX);
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let handle =
                    StatusHandle::new(Rc::clone(all_devices), cancel_token.clone(), main_scope);
                let subscriber = subscribed.then(|| handle.broadcaster().subscribe());
                handle.broadcast_status(all_devices);
                let ((), counted) =
                    crate::alloc_count::count_allocations(|| handle.broadcast_status(all_devices));
                allocations.set(counted);
                drop(subscriber);
                cancel_token.cancel();
                Ok(())
            })
            .await
            .unwrap();
            allocations.get()
        })
    }

    /// Goal: a tick's broadcast allocates nothing while nobody listens, and with a subscriber
    /// a fixed two times plus twice per device. Method: count a warm broadcast of one device
    /// and of three, without and with a subscriber.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_broadcast_allocates_only_for_subscribers_and_per_device() {
        let one_device = devices_with_history(1);
        let three_devices = devices_with_history(3);

        assert_eq!(warm_broadcast_allocations(&one_device, false), 0);
        assert_eq!(warm_broadcast_allocations(&three_devices, false), 0);
        // The collected `Vec` and its `Arc`, then each device's uid and status copy.
        assert_eq!(warm_broadcast_allocations(&one_device, true), 4);
        assert_eq!(warm_broadcast_allocations(&three_devices, true), 8);
    }
}
