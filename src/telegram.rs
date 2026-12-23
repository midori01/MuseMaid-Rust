use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use grammers_client::peer::Peer;
use grammers_client::sender::ConnectionParams;
use grammers_client::{tl, Client, SenderPool};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerId, PeerRef};
use grammers_session::updates::UpdatesLike;
use grammers_session::Session;
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;

use crate::flood_wait::FloodWait;
use crate::proxy::Egress;
use crate::util::{create_parent, restrict_session};

pub struct Connection {
    pub client: Client,
    pub session: Arc<SqliteSession>,
    session_path: PathBuf,
    quit: Box<dyn Fn() + Send + Sync>,
    pool: JoinHandle<()>,
    _egress: Egress,
}

impl Connection {
    pub async fn open(
        session_path: &Path,
        api_id: i32,
        proxy_url: Option<&str>,
        direct: bool,
    ) -> Result<(Self, Receiver<UpdatesLike>)> {
        ensure!(
            session_path.file_name().is_none_or(|name| name != "pagermaid.session"),
            "refusing to open the Pyrogram session {}",
            session_path.display()
        );
        create_parent(session_path)?;
        let session = Arc::new(SqliteSession::open(session_path).await.context("cannot open the session file")?);
        restrict_session(session_path);

        let egress = if direct { Egress::direct() } else { Egress::open(proxy_url).await? };
        eprintln!("musemaid: connecting ({})", egress.description);
        let params = ConnectionParams {
            device_model: "MuseMaid-Rust".into(),
            system_version: std::env::consts::OS.into(),
            app_version: crate::VERSION.into(),
            proxy_url: egress.url.clone(),
            // A full queue silently drops updates; the default of 100
            // overflows in reconnect bursts.
            updates_channel_capacity: std::num::NonZeroUsize::new(10_000).expect("not zero"),
            retry_policy: Box::new(FloodWait),
            ..Default::default()
        };
        let pool = SenderPool::with_configuration(Arc::clone(&session), api_id, params);
        let handle = pool.handle.clone();
        let connection = Self {
            client: Client::new(pool.handle),
            session,
            session_path: session_path.into(),
            quit: Box::new(move || {
                handle.thin.quit();
            }),
            pool: tokio::spawn(async move {
                pool.runner.run().await;
            }),
            _egress: egress,
        };
        Ok((connection, pool.updates))
    }

    pub async fn close(self) {
        (self.quit)();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.pool).await;
        restrict_session(&self.session_path);
    }
}

/// Reference to a chat by its bot API id, with the access hash if cached.
pub async fn peer_ref(session: &SqliteSession, chat_id: i64) -> Option<PeerRef> {
    let id = PeerId::from_bot_api_dialog_id(chat_id)?;
    let cached = session.peer_ref(id).await.ok().flatten();
    Some(cached.unwrap_or_else(|| id.to_ambient_ref()))
}

/// The forum topic that holds messages without one.
pub const GENERAL_TOPIC: i32 = 1;

pub fn is_forum(peer: &Peer) -> bool {
    matches!(peer, Peer::Group(group) if matches!(&group.raw, tl::enums::Chat::Channel(chat) if chat.forum))
}

/// `(reply target, forum topic)` of a message. A message directly in a topic
/// technically replies to the topic's root; that is not a reply target.
pub fn reply_ids(header: Option<&tl::enums::MessageReplyHeader>) -> (Option<i32>, Option<i32>) {
    let Some(tl::enums::MessageReplyHeader::Header(header)) = header else {
        return (None, None);
    };
    let reply = header.reply_to_msg_id;
    if !header.forum_topic {
        return (reply, None);
    }
    let topic = header.reply_to_top_id.or(reply);
    (reply.filter(|_| reply != topic), topic)
}

pub fn messages(response: tl::enums::messages::Messages) -> Vec<tl::types::Message> {
    use tl::enums::messages::Messages;
    let messages = match response {
        Messages::Messages(m) => m.messages,
        Messages::Slice(m) => m.messages,
        Messages::ChannelMessages(m) => m.messages,
        Messages::NotModified(_) => Vec::new(),
    };
    let plain = |message| match message {
        tl::enums::Message::Message(message) => Some(message),
        _ => None,
    };
    messages.into_iter().filter_map(plain).collect()
}
