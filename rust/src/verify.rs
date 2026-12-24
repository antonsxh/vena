//! Verifying devices and people by comparing emoji.
//!
//! A verification is a conversation between two devices, so it lives in the process that hosts the
//! account. Each one is a flow; its steps go out as `verification` events and are answered by ID.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::StreamExt;
use matrix_sdk::{
    Client, Room,
    encryption::verification::{
        QrVerification, QrVerificationData, QrVerificationState, SasState, SasVerification,
        Verification, VerificationRequest, VerificationRequestState,
    },
    ruma::{
        OwnedDeviceId, UserId,
        events::{
            key::verification::{VerificationMethod, request::ToDeviceKeyVerificationRequestEvent},
            room::message::{MessageType, OriginalSyncRoomMessageEvent},
        },
    },
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::error::{OpError, OpResult, chain};

type Events = broadcast::Sender<Arc<Value>>;

struct Flow {
    request: VerificationRequest,
    sas: Option<SasVerification>,
    qr: Option<QrVerification>,
    /// Whether this side shows a QR code instead of comparing emoji.
    show: bool,
    /// Whether this side reads the other one's QR code.
    scan: bool,
    /// The last step published, for those who ask later.
    step: Value,
}

#[derive(Clone)]
pub struct Flows {
    open: Arc<Mutex<HashMap<String, Flow>>>,
    events: Events,
}

impl Flows {
    pub fn new(client: &Client, events: Events) -> Self {
        let flows = Self { open: Arc::default(), events };
        // From another device of ours, or from a stranger's.
        let incoming = flows.clone();
        client.add_event_handler(
            move |event: ToDeviceKeyVerificationRequestEvent, client: Client| {
                let flows = incoming.clone();
                async move {
                    let id = event.content.transaction_id.to_string();
                    flows.arrived(&client, &event.sender, &id).await;
                }
            },
        );
        // Other people ask in the direct chat.
        let incoming = flows.clone();
        client.add_event_handler(
            move |event: OriginalSyncRoomMessageEvent, _: Room, client: Client| {
                let flows = incoming.clone();
                async move {
                    if let MessageType::VerificationRequest(_) = &event.content.msgtype {
                        flows.arrived(&client, &event.sender, event.event_id.as_str()).await;
                    }
                }
            },
        );
        flows
    }

    async fn arrived(&self, client: &Client, sender: &UserId, id: &str) {
        let request = client.encryption().get_verification_request(sender, id).await;
        // Our own requests come back through the room.
        if let Some(request) = request.filter(|r| !r.we_started()) {
            self.track(client, request, false);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Flow>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn step(&self, id: &str, state: &str, more: Value) {
        let mut flows = self.lock();
        let Some(flow) = flows.get_mut(id) else { return };
        let mut step = json!({
            "type": "verification", "flow": id, "state": state,
            "user_id": flow.request.other_user_id(), "started_here": flow.request.we_started(),
        });
        if let (Some(step), Value::Object(more)) = (step.as_object_mut(), more) {
            step.extend(more);
        }
        if flow.step == step {
            return;
        }
        flow.step = step.clone();
        if matches!(state, "done" | "cancelled") {
            flows.remove(id);
        }
        let _ = self.events.send(Arc::new(step));
    }

    fn track(&self, client: &Client, request: VerificationRequest, show: bool) -> String {
        let id = request.flow_id().to_owned();
        let flow = Flow {
            request: request.clone(),
            sas: None,
            qr: None,
            show,
            scan: false,
            step: Value::Null,
        };
        let known = self.lock().insert(id.clone(), flow).is_some();
        if !known {
            tokio::spawn(self.clone().drive(client.clone(), id.clone(), request));
        }
        id
    }

    async fn drive(self, client: Client, id: String, request: VerificationRequest) {
        // Listening starts before looking, so that no change falls in between.
        let mut changes = request.changes();
        let mut state = Some(request.state());
        while let Some(now) = state {
            match now {
                VerificationRequestState::Created { .. } => self.step(&id, "waiting", json!({})),
                VerificationRequestState::Requested { other_device_data, .. } => {
                    let device = json!({ "device_id": other_device_data.device_id() });
                    self.step(&id, "requested", device);
                }
                VerificationRequestState::Ready { .. } => {
                    let (show, scan) =
                        self.lock().get(&id).map_or((false, false), |f| (f.show, f.scan));
                    if show {
                        return self.show_code(&client, &id, &request, changes).await;
                    }
                    if scan {
                        self.step(&id, "scan", json!({}));
                        state = changes.next().await;
                        continue;
                    }
                    self.step(&id, "ready", json!({}));
                    // Whoever asked begins. If the other side leaves it to us, we do after a while.
                    if !request.we_started() {
                        let next = tokio::time::timeout(Duration::from_secs(4), changes.next());
                        if let Ok(next) = next.await {
                            state = next;
                            continue;
                        }
                    }
                    if let Err(error) = request.start_sas().await {
                        let _ = request.cancel().await;
                        let error = OpError::from(error).message;
                        return self.step(&id, "cancelled", json!({ "reason": error }));
                    }
                }
                VerificationRequestState::Transitioned { verification, .. } => {
                    return match verification {
                        Verification::SasV1(sas) => self.compare(&client, &id, sas).await,
                        Verification::QrV1(qr) => self.follow_code(&client, &id, qr).await,
                        _ => {
                            let _ = request.cancel().await;
                            let reason = "the other device wants a method Vena does not know";
                            self.step(&id, "cancelled", json!({ "reason": reason }));
                        }
                    };
                }
                VerificationRequestState::Done => return self.finish(&client, &id).await,
                VerificationRequestState::Cancelled(info) => {
                    return self.step(&id, "cancelled", json!({ "reason": info.reason() }));
                }
            }
            state = changes.next().await;
        }
    }

    /// The signature that makes it count is uploaded at the end of the sync that brought the last
    /// message. Announced earlier, a command would exit and take the signature with it.
    async fn finish(&self, client: &Client, id: &str) {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.wait_for_sync()).await;
        self.step(id, "done", json!({}));
    }

    async fn show_code(
        &self,
        client: &Client,
        id: &str,
        request: &VerificationRequest,
        mut changes: impl futures_util::Stream<Item = VerificationRequestState> + Unpin,
    ) {
        let code = match request.generate_qr_code().await {
            Ok(Some(code)) => code,
            Ok(None) => {
                let _ = request.cancel().await;
                let reason = "the other device cannot scan QR codes; try emoji";
                return self.step(id, "cancelled", json!({ "reason": reason }));
            }
            Err(error) => {
                let _ = request.cancel().await;
                let error = OpError::from(error).message;
                return self.step(id, "cancelled", json!({ "reason": error }));
            }
        };
        let bytes = code.to_bytes().unwrap_or_default();
        self.step(id, "show", json!({ "qr": modules(&bytes) }));
        // The other side may give up on the request before it scans anything.
        let gone = async {
            while let Some(state) = changes.next().await {
                if let VerificationRequestState::Cancelled(info) = state {
                    return info.reason().to_owned();
                }
            }
            std::future::pending().await
        };
        tokio::select! {
            () = self.follow_code(client, id, code) => {}
            reason = gone => self.step(id, "cancelled", json!({ "reason": reason })),
        }
    }

    async fn follow_code(&self, client: &Client, id: &str, qr: QrVerification) {
        let mut changes = qr.changes();
        if let Some(flow) = self.lock().get_mut(id) {
            flow.qr = Some(qr.clone());
        }
        let mut state = Some(qr.state());
        while let Some(now) = state {
            match now {
                QrVerificationState::Scanned => self.step(id, "scanned", json!({})),
                QrVerificationState::Confirmed | QrVerificationState::Reciprocated => {
                    self.step(id, "confirmed", json!({}));
                }
                QrVerificationState::Done { .. } => return self.finish(client, id).await,
                QrVerificationState::Cancelled(info) => {
                    return self.step(id, "cancelled", json!({ "reason": info.reason() }));
                }
                QrVerificationState::Started => {}
            }
            state = changes.next().await;
        }
    }

    async fn compare(&self, client: &Client, id: &str, sas: SasVerification) {
        let mut changes = sas.changes();
        if let Some(flow) = self.lock().get_mut(id) {
            flow.sas = Some(sas.clone());
        }
        let mut state = Some(sas.state());
        while let Some(now) = state {
            match now {
                SasState::Started { .. } => {
                    if !sas.we_started()
                        && let Err(error) = sas.accept().await
                    {
                        let error = OpError::from(error).message;
                        return self.step(id, "cancelled", json!({ "reason": error }));
                    }
                }
                SasState::KeysExchanged { emojis, decimals } => {
                    let emoji: Vec<Value> = emojis
                        .iter()
                        .flat_map(|e| e.emojis.iter())
                        .map(|e| json!({ "symbol": e.symbol, "name": e.description }))
                        .collect();
                    let numbers = [decimals.0, decimals.1, decimals.2];
                    self.step(id, "compare", json!({ "emoji": emoji, "numbers": numbers }));
                }
                SasState::Confirmed => self.step(id, "confirmed", json!({})),
                SasState::Done { .. } => return self.finish(client, id).await,
                SasState::Cancelled(info) => {
                    return self.step(id, "cancelled", json!({ "reason": info.reason() }));
                }
                SasState::Created { .. } | SasState::Accepted { .. } => {}
            }
            state = changes.next().await;
        }
    }

    pub async fn start(
        &self,
        client: &Client,
        user: &UserId,
        device: Option<&str>,
        show: bool,
    ) -> OpResult {
        let methods = if show {
            vec![VerificationMethod::QrCodeShowV1, VerificationMethod::ReciprocateV1]
        } else {
            vec![VerificationMethod::SasV1]
        };
        let encryption = client.encryption();
        let unknown =
            |what: &str| OpError::new("not_found", format!("{what} has no encryption keys"));
        let request = if let Some(device) = device {
            let id = OwnedDeviceId::from(device);
            let found = encryption.get_device(user, &id).await;
            let found = found.map_err(|e| OpError::new("internal", e.to_string()))?;
            let device = found.ok_or_else(|| unknown(id.as_str()))?;
            device.request_verification_with_methods(methods).await?
        } else {
            let identity = encryption.request_user_identity(user).await?;
            let identity = identity.ok_or_else(|| unknown(user.as_str()))?;
            let asked = identity.request_verification_with_methods(methods).await;
            asked.map_err(|e| OpError::new("server", crate::error::chain(&e)))?
        };
        Ok(json!({ "flow": self.track(client, request, show) }))
    }

    pub fn list(&self) -> Value {
        json!({ "flows": self.lock().values().map(|f| f.step.clone()).collect::<Vec<_>>() })
    }

    pub async fn answer(&self, id: &str, answer: &str, path: Option<&Path>) -> OpResult {
        let found = self.lock().get(id).map(|f| (f.request.clone(), f.sas.clone(), f.qr.clone()));
        let (request, sas, qr) =
            found.ok_or_else(|| OpError::new("not_found", "this verification is over"))?;
        let early = || OpError::invalid("there are no emoji to compare yet");
        match answer {
            "accept" => {
                request.accept_with_methods(vec![VerificationMethod::SasV1]).await?;
            }
            "accept_scan" => {
                if let Some(flow) = self.lock().get_mut(id) {
                    flow.scan = true;
                }
                let methods =
                    vec![VerificationMethod::QrCodeScanV1, VerificationMethod::ReciprocateV1];
                request.accept_with_methods(methods).await?;
            }
            "scan" => {
                let path = path.ok_or_else(|| OpError::invalid("`path` is required"))?;
                let bytes = read_code(&tokio::fs::read(path).await?)?;
                let wrong = |e: &dyn std::error::Error| {
                    OpError::invalid(format!("not the code of this verification: {}", chain(e)))
                };
                let data = QrVerificationData::from_bytes(bytes).map_err(|e| wrong(&e))?;
                let started = request.scan_qr_code(data).await.map_err(|e| wrong(&e))?;
                started.ok_or_else(|| OpError::invalid("there is nothing to scan yet"))?;
            }
            "match" if qr.is_some() => qr.ok_or_else(early)?.confirm().await?,
            "mismatch" if qr.is_some() => qr.ok_or_else(early)?.cancel().await?,
            "match" => sas.ok_or_else(early)?.confirm().await?,
            "mismatch" => sas.ok_or_else(early)?.mismatch().await?,
            "cancel" => match sas {
                Some(sas) => sas.cancel().await?,
                None => request.cancel().await?,
            },
            _ => {
                return Err(OpError::invalid(
                    "`answer` is accept, accept_scan, scan, match, mismatch or cancel",
                ));
            }
        }
        Ok(json!({ "flow": id, "answer": answer }))
    }
}

/// A QR code as rows of `1` for dark and `0` for light, without a border.
pub fn modules(bytes: &[u8]) -> Vec<String> {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(bytes, qrcode::EcLevel::L) else {
        return Vec::new();
    };
    let dark = |c: &qrcode::Color| if *c == qrcode::Color::Dark { '1' } else { '0' };
    code.to_colors().chunks(code.width()).map(|row| row.iter().map(dark).collect()).collect()
}

/// The bytes of the QR code in a picture.
pub fn read_code(picture: &[u8]) -> Result<Vec<u8>, OpError> {
    let grey = crate::picture::decode(picture)?.to_luma8();
    let (width, height) = (grey.width() as usize, grey.height() as usize);
    let at = |x: usize, y: usize| grey.get_pixel(x as u32, y as u32)[0];
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(width, height, at);
    for grid in prepared.detect_grids() {
        let mut bytes = Vec::new();
        if grid.decode_to(&mut bytes).is_ok() {
            return Ok(bytes);
        }
    }
    Err(OpError::invalid("there is no readable QR code in this picture"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_code_can_be_read_back() {
        // Verification codes are binary, zero bytes and all.
        let secret: Vec<u8> = (0..120u8).map(|i| i.wrapping_mul(37)).collect();
        let rows = modules(&secret);
        let side = (rows.len() as u32 + 8) * 4;
        let picture = image::GrayImage::from_fn(side, side, |x, y| {
            let at = |v: u32| (v / 4).checked_sub(4).map(|v| v as usize);
            let dark = at(x).zip(at(y)).and_then(|(x, y)| rows.get(y)?.as_bytes().get(x).copied());
            image::Luma([if dark == Some(b'1') { 0 } else { 255 }])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
        assert_eq!(read_code(png.get_ref()).unwrap(), secret);
    }
}
