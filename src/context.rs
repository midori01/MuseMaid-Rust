use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use grammers_client::media::Uploaded;
use grammers_client::message::{InputMessage, InputRichMessage, Message};
use grammers_client::{tl, Client};
use grammers_session::storages::SqliteSession;
use grammers_session::types::PeerRef;
use tokio::sync::Notify;
use tokio::time::sleep;

use crate::config::Config;
use crate::markdown;
use crate::runtime::RestartPending;
use crate::state::State;
use crate::telegram::{messages, GENERAL_TOPIC};

pub struct App {
    pub client: Client,
    pub session: Arc<SqliteSession>,
    pub config: Config,
    pub prefix: String,
    pub sudo_prefix: String,
    pub self_id: i64,
    pub log_chat: Option<PeerRef>,
    pub state: Mutex<State>,
    pub state_path: PathBuf,
    pub started: Instant,
    pub shutdown: Notify,
}

impl App {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("state lock")
    }

    /// Send to the log chat, if there is one.
    pub async fn log(&self, text: &str) -> Result<()> {
        if let Some(chat) = self.log_chat {
            self.client.send_message(chat, markdown::message(text)).await.context("log chat")?;
        }
        Ok(())
    }

    pub async fn upload(&self, name: &str, data: &[u8]) -> Result<Uploaded> {
        Ok(self.client.upload_stream(&mut &data[..], data.len(), name.into()).await?)
    }

    pub fn restart_path(&self) -> PathBuf {
        format!("{}.restart-pending", self.state_path.display()).into()
    }
}

/// One command invocation.
pub struct Ctx {
    pub app: Arc<App>,
    pub msg: Message,
    pub peer: PeerRef,
    /// Bot API ids; `sender_id` is 0 when Telegram names no sender.
    pub chat_id: i64,
    pub sender_id: i64,
    pub is_self: bool,
    /// Allowed only by the public `-sum` list.
    pub public_sum: bool,
    pub args: String,
    pub reply_id: Option<i32>,
    pub reply: Option<Message>,
    pub topic: Option<i32>,
    /// The message holding our output: the command itself, or a reply to it
    /// when someone else sent the command.
    pub answer: Mutex<Option<i32>>,
}

impl Ctx {
    pub fn client(&self) -> &Client {
        &self.app.client
    }

    pub fn words(&self) -> Vec<&str> {
        self.args.split_whitespace().collect()
    }

    pub fn answer_id(&self) -> Option<i32> {
        *self.answer.lock().expect("answer lock")
    }

    /// Message to reply to so that a new message lands in the same topic.
    fn topic_root(&self) -> Option<i32> {
        self.topic.filter(|id| *id != GENERAL_TOPIC)
    }

    /// The same for raw requests.
    pub fn reply_to_topic(&self) -> Option<tl::enums::InputReplyTo> {
        let message = tl::types::InputReplyToMessage {
            reply_to_msg_id: self.topic_root()?,
            top_msg_id: None,
            reply_to_peer_id: None,
            quote_text: None,
            quote_rich: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
        };
        Some(message.into())
    }

    /// Whether the command replies to a message; tells the user if not.
    pub async fn needs_reply(&self) -> Result<Option<&Message>> {
        if self.reply.is_none() {
            self.edit("Something went wrong ~ You don't seem to reply to a message.").await?;
        }
        Ok(self.reply.as_ref())
    }

    /// Up to `limit` messages of this chat, or forum topic, from the command
    /// back to `min_id`; newest first.
    pub async fn history(&self, limit: usize, min_id: i32) -> Result<Vec<Message>> {
        let mut found = Vec::new();
        let Some(topic) = self.topic else {
            let mut messages = self.client().iter_messages(self.peer).offset_id(self.msg.id() + 1).limit(limit);
            while let Some(message) = messages.next().await?.filter(|message| message.id() >= min_id) {
                found.push(message);
            }
            return Ok(found);
        };
        let mut offset_id = self.msg.id() + 1;
        while found.len() < limit {
            let page = tl::functions::messages::GetReplies {
                peer: self.peer.into(),
                msg_id: topic,
                offset_id,
                offset_date: 0,
                add_offset: 0,
                limit: (limit - found.len()).min(100) as i32,
                max_id: 0,
                min_id: min_id.saturating_sub(1),
                hash: 0,
            };
            let ids: Vec<i32> = messages(self.client().invoke(&page).await?).iter().map(|m| m.id).collect();
            let Some(last) = ids.last() else { break };
            offset_id = *last;
            // Fetched again by id: only then do they come with their senders.
            found.extend(self.client().get_messages_by_id(self.peer, &ids).await?.into_iter().flatten());
        }
        Ok(found)
    }

    pub async fn delete(&self, ids: &[i32]) -> Result<()> {
        for ids in ids.chunks(100) {
            self.client().delete_messages(self.peer, ids).await?;
        }
        Ok(())
    }

    /// Show markdown as the command's output.
    pub async fn edit(&self, text: &str) -> Result<()> {
        self.put(markdown::message(text).link_preview(true)).await
    }

    pub async fn edit_without_preview(&self, text: &str) -> Result<()> {
        self.put(markdown::message(text).link_preview(false)).await
    }

    async fn put(&self, message: InputMessage) -> Result<()> {
        let Some(id) = self.answer_id() else {
            let sent = self.client().send_message(self.peer, message.reply_to(Some(self.msg.id()))).await?;
            *self.answer.lock().expect("answer lock") = Some(sent.id());
            return Ok(());
        };
        ignore_unmodified(self.client().edit_message(self.peer, id, message).await)
    }

    /// grammers' own edit has no support for rich messages.
    pub async fn edit_rich(&self, html: &str) -> Result<()> {
        let rich = InputRichMessage::html(html.to_string());
        let Some(id) = self.answer_id() else {
            return self.put(InputMessage::new().rich_message(rich)).await;
        };
        let request = tl::functions::messages::EditMessage {
            no_webpage: false,
            invert_media: false,
            peer: self.peer.into(),
            id,
            message: None,
            media: None,
            reply_markup: None,
            entities: None,
            schedule_date: None,
            schedule_repeat_period: None,
            quick_reply_shortcut_id: None,
            rich_message: Some(rich.raw),
        };
        ignore_unmodified(self.client().invoke(&request).await.map(|_| ()))
    }

    /// Show a short-lived notice.
    pub async fn edit_delete(&self, text: &str) -> Result<()> {
        self.edit(text).await?;
        sleep(Duration::from_secs(5)).await;
        self.delete_answer().await
    }

    /// Remove our output, which is also the command message if it is ours.
    pub async fn delete_answer(&self) -> Result<()> {
        if let Some(id) = self.answer_id() {
            self.delete(&[id]).await?;
        }
        Ok(())
    }

    /// Send a new message to the same chat and topic.
    pub async fn send(&self, message: InputMessage) -> Result<Message> {
        Ok(self.client().send_message(self.peer, message.reply_to(self.topic_root())).await?)
    }

    /// Send a new message as a reply to the message that the command replies to.
    pub async fn send_reply(&self, message: InputMessage) -> Result<Message> {
        if self.reply_id.is_none() {
            return self.send(message).await;
        }
        Ok(self.client().send_message(self.peer, message.reply_to(self.reply_id)).await?)
    }

    /// Show `text`, which the next process completes, and restart.
    pub async fn restart(&self, text: &str) {
        let shown = match self.edit(text).await {
            Ok(()) => self.save_restart(text),
            Err(e) => Err(e),
        };
        if let Err(e) = shown {
            eprintln!("musemaid: restart message: {e:#}");
        }
        eprintln!("musemaid: restart requested");
        self.app.shutdown.notify_one();
    }

    fn save_restart(&self, text: &str) -> Result<()> {
        let message_id = self.answer_id().context("no message to complete")?;
        RestartPending { chat_id: self.chat_id, message_id, text: text.into() }.save(&self.app.restart_path())
    }
}

fn ignore_unmodified(result: Result<(), grammers_client::InvocationError>) -> Result<()> {
    match result {
        Err(e) if !e.is("MESSAGE_NOT_MODIFIED") => Err(e.into()),
        _ => Ok(()),
    }
}
