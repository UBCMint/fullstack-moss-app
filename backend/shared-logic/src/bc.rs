//! Fan-out for a live session.
//!
//! [`start_broadcast`] is the runtime core of one websocket connection. It spawns:
//!
//! - the mock EEG + EMG generator ([`generate_mock_data`]), always on for now; comment it out
//!   to use a real headset. Its channel counts come from `EEG_CHANNEL_COUNT` /
//!   `EMG_CHANNEL_COUNT` (default 8 + 4). Nothing else reads those: a session's layout comes
//!   from the LSL stream it connects to,
//! - the acquisition loop ([`receive_eeg`]), which batches samples, runs the processing chain
//!   and ML, and publishes [`SessionBatch`]es on a `tokio::broadcast` channel (capacity 1000),
//! - [`ws_receiver`], which first sends the client the stream metadata (channel names, as soon
//!   as the acquisition loop has found the stream and its layout), then serializes each batch's
//!   *processed* packet to JSON and sends it,
//! - [`db_receiver`], which inserts each batch's *raw* samples into `eeg_data` for the session.
//!
//! `start_broadcast` returns once acquisition stops (after the cancellation token fires, or
//! right away if the session couldn't start, in which case it sends the client an error frame
//! and cancels the token). It doesn't wait for the websocket or DB consumers, so the last
//! packet can reach the client after `"confirmed closing"`.

use tokio::sync::broadcast;
use tokio::sync::broadcast::Receiver;
use tokio::sync::oneshot;

use crate::channels::{ChannelLabels, ChannelLayout};

use crate::db::{get_db_client, insert_batch_eeg};
use crate::lsl::{receive_eeg, SessionBatch};
use crate::mockeeg::generate_mock_data;
use crate::packet::StreamMetadata;
use crate::pipeline::ProcessingPlan;
use crate::protocol::{ClientError, ErrorCode};
use futures_util::stream::SplitSink;
use futures_util::SinkExt;
use log::{error, info, warn};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};
use tokio_util::sync::CancellationToken;

// starts the broadcast by spawning async sender and receiver tasks.
pub async fn start_broadcast(
    write: Arc<Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>>,
    cancel_token: CancellationToken,
    plan: ProcessingPlan,
    session_id: i32,
) {
    // Channel counts for the mock source only; a real session's layout is read from the stream.
    let mock_layout = match ChannelLayout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            error!("Invalid mock channel layout: {}", e);
            cancel_token.cancel();
            send_error(
                &write,
                ClientError::new(
                    ErrorCode::InternalError,
                    format!("The mock EEG settings are invalid: {}", e),
                ),
            )
            .await;
            return;
        }
    };

    let (tx, _rx) = broadcast::channel::<Arc<SessionBatch>>(1000); // size of the broadcast buffer, not recommand below 500, websocket will miss messages
    let rx_ws = tx.subscribe();
    let rx_db = tx.subscribe();
    let generator_token = cancel_token.clone();

    ////// spawn the mock data generator, comment out when connecting to the muse headset.
    tokio::spawn(async move {
        if let Err(e) = generate_mock_data(mock_layout, generator_token).await {
            error!("Mock data generation failed: {}", e);
        }
    });
    ////// comment out the code above when connecting to the muse headset.

    //spawn a sender task
    let tx_clone = tx.clone();
    let sender_token = cancel_token.clone();
    let (layout_tx, layout_rx) = oneshot::channel::<ChannelLayout>();
    let sender =
        tokio::spawn(async move { receive_eeg(tx_clone, sender_token, plan, layout_tx).await });

    // Subscribe for websocket Receiver. The client needs the channel layout before any batch,
    // and it is only known once the stream has been found, so wait for it here: batches are
    // buffered in the broadcast channel until this task starts reading them.
    let write_clone = write.clone();
    tokio::spawn(async move {
        let Ok(layout) = layout_rx.await else {
            return; // no stream: start_broadcast reports why
        };
        let labels = ChannelLabels::from_env(&layout).unwrap_or_else(|e| {
            warn!("Ignoring channel labels: {}", e);
            ChannelLabels::generic(&layout)
        });
        if let Err(e) = send_metadata(&write_clone, StreamMetadata { channels: labels }).await {
            error!("Failed to send stream metadata: {}", e);
            return;
        }
        ws_receiver(&write_clone, rx_ws).await;
    });

    // Subscribe for database Receiver
    tokio::spawn(async move {
        db_receiver(rx_db, session_id).await;
    });

    //waits for sender to complete.
    let failure = match sender.await {
        Ok(Ok(_)) => {
            info!("Task finished successfully");
            None
        }
        Ok(Err(e)) => Some(e),
        Err(e) => {
            error!("Task panicked: {:?}", e);
            Some(ClientError::new(
                ErrorCode::InternalError,
                "The EEG receiver stopped unexpectedly.",
            ))
        }
    };

    if let Some(e) = failure {
        error!("Session {} could not run: {}", session_id, e);
        // stops the mock generator too
        cancel_token.cancel();
        send_error(&write, e).await;
    }
}

// Sends an error frame to the client.
async fn send_error(
    write: &Arc<Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>>,
    err: ClientError,
) {
    let mut write_guard = write.lock().await;
    if let Err(send_err) = write_guard.send(Message::Text(err.to_json())).await {
        error!("Failed to send error to client: {}", send_err);
    }
}

// Serializes the stream metadata and sends it as one text frame.
async fn send_metadata(
    write: &Arc<Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>>,
    metadata: StreamMetadata,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let msg = serde_json::to_string(&metadata)?;
    info!("Sending stream metadata: {}", msg);
    write.lock().await.send(Message::Text(msg)).await?;
    Ok(())
}

// ws_broadcast_receiver takes a EEGDataPacket  struct from the broadcast sender, and converts it to JSON, then send it to the connected websocket client.
pub async fn ws_receiver(
    write: &Arc<Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>>,
    mut rx_ws: Receiver<Arc<SessionBatch>>,
) {
    let mut packet_count = 0; // for debug purposes
    let mut sample_count = 0; // for debug purposes
    let mut dropped = 0; // for debug purposes

    // loops to hanle messages coming in from broadcast
    loop {
        match rx_ws.recv().await {
            Ok(batch) => {
                let eeg_packet = &batch.processed;
                match serde_json::to_string(&eeg_packet) {
                    Ok(msg) => {
                        // info!("websocket got: {}", msg);  // debug purposes
                        let num_samples = eeg_packet.len();
                        info!("websocket got packet with {} samples", num_samples);
                        packet_count += 1; // for debug purposes
                        sample_count += num_samples;
                        let mut write_guard = write.lock().await;
                        if let Err(e) = write_guard.send(Message::Text(msg)).await {
                            error!("Failed to send message: {}", e);
                            break;
                        }
                    }
                    Err(e) => {
                        error!("Failed to serialize EEGDataPacket  to JSON: {}", e);
                        dropped += 1;
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                error!("Receiver lagged, missed {} messages", n);
                dropped += 1; // for debug purposes
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                info!("Sender closed");
                break;
            }
        }
    }
    info!(
        "Websocket got {} packets ({} total samples), and dropped {} msg",
        packet_count, sample_count, dropped
    ) // for debug purposes
}

//db_broadcast_receiver takes EEGDataPacket  struct from the broadcast sender and inserts it into the database
// it inserts as a batch of 100.
pub async fn db_receiver(mut rx_db: Receiver<Arc<SessionBatch>>, session_id: i32) {
    let db_client = get_db_client();

    let mut packet_count = 0; // for debug purposes
    let mut sample_count = 0; // for debug purposes
    let mut dropped = 0; // for debug purposes

    loop {
        match rx_db.recv().await {
            Ok(batch) => {
                let num_samples = batch.raw.timestamps.len();
                info!("Database got packet with {} samples", num_samples); // debug purposes
                packet_count += 1; // for debug purposes
                sample_count += num_samples; // for debug purposes

                let db_client_clone = db_client.clone();

                // Insert the packet directly
                tokio::spawn(async move {
                    let now = Instant::now(); // for debug purposes
                    if let Err(e) = insert_batch_eeg(&db_client_clone, session_id, &batch.raw).await
                    {
                        error!("Packet insert failed: {:?}", e);
                    }
                    info!("Packet insert took {:?}", now.elapsed()); // for debug purposes
                });
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                error!("Receiver lagged, missed {} messages", n);
                dropped += 1; // for debug purposes
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                info!("DataBase Sender closed, finishing remaining work.");
                break;
            }
        }
    }
    info!(
        "database got {} packets ({} total samples), and dropped {} msg",
        packet_count, sample_count, dropped
    )
}
