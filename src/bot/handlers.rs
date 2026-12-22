//! Update handlers: group messages and their edits, member joins and
//! private commands.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use teloxide::prelude::*;
use teloxide::types::{Chat, ChatMemberUpdated, MessageEntityKind, MessageId, MessageKind, User};

use telegram_antispam_shield::access::Access;
use telegram_antispam_shield::config::Action;
use telegram_antispam_shield::flood::{FloodVerdict, IncomingMessage};
use telegram_antispam_shield::moderation::{MessageFacts, Reason, Verdict};
use telegram_antispam_shield::shield::Incoming;
use telegram_antispam_shield::trust;

use super::actions::{self, FloodAction, Sender};
use super::reports::{self, Incident};
use super::{chats, commands, polling, rights, AppState};

const START_TEXT: &str = "🛡 Anti-Spam Shield is running.\n\n\
Add me to your group and grant the \"Delete messages\" admin right. \
I will automatically remove spam in Russian and English.\n\n\
Private: /status (owner). In a group, admins with the \"Ban users\" and \
\"Delete messages\" rights reply to a message with /spam (delete, ban, learn), \
/ban or /warn.";

/// What `/status` tells anyone but the owner: nothing about the configuration.
const STATUS_FOR_OTHERS: &str = "🛡 Anti-Spam Shield is running. \
/status details are only for the bot's owner (ANTISPAM_OWNER_ID).";

/// How old a message may be for its edit to be judged. Members can edit their
/// messages for 48 hours; the extra hour covers late delivery. Only people
/// who may pin messages can edit later, and those are normally admins.
const EDIT_WINDOW_SECS: i64 = 49 * 60 * 60;

pub async fn on_message(bot: Bot, msg: Message, state: Arc<AppState>) -> ResponseResult<()> {
    if msg.chat.is_private() {
        return on_private_message(&bot, &msg, &state).await;
    }
    // Only moderate groups and supergroups.
    if !(msg.chat.is_group() || msg.chat.is_supergroup()) {
        return Ok(());
    }
    if !chat_allowed(&bot, &state, msg.chat.id).await {
        return Ok(());
    }

    if let Some(members) = msg.new_chat_members() {
        for member in members.iter().filter(|m| !m.is_bot) {
            on_join(&bot, &state, &msg.chat, member, Some(msg.id)).await;
        }
        delete_service_message(&bot, &state, &msg).await;
        return Ok(());
    }
    if msg.left_chat_member().is_some() {
        delete_service_message(&bot, &state, &msg).await;
        return Ok(());
    }

    if let Some(command) = msg
        .text()
        .and_then(|t| commands::parse(t, &state.bot_username))
    {
        let as_group = msg
            .sender_chat
            .as_ref()
            .is_some_and(|c| c.id == msg.chat.id);
        let action = command.action();
        let from = msg.from.as_ref();
        match rights::authorize(&bot, &state, msg.chat.id, from, as_group, action).await {
            Access::Allowed => {
                commands::run(&bot, &state, &msg, command).await;
                return Ok(());
            }
            // Not an admin: an ordinary message, moderated below.
            Access::NotAdmin => {}
            refused => {
                commands::refuse(&bot, &msg, refused).await;
                return Ok(());
            }
        }
    }

    moderate(&bot, &state, &msg, false).await;
    Ok(())
}

/// An edited group message is checked like a new one, so a member cannot
/// post something harmless and later edit it into spam. Edits run no
/// commands and count toward neither flood, repeats nor trust.
///
/// Telegram also sends `edited_message` when nobody edited anything (a field
/// the bot does not see changed), even for messages from months ago. Members
/// cannot edit those any more, so they are skipped (see [`is_stale_edit`]).
pub async fn on_edited_message(bot: Bot, msg: Message, state: Arc<AppState>) -> ResponseResult<()> {
    if !(msg.chat.is_group() || msg.chat.is_supergroup()) {
        return Ok(());
    }
    if !chat_allowed(&bot, &state, msg.chat.id).await {
        return Ok(());
    }
    if is_stale_edit(&msg, trust::unix_now()) {
        tracing::info!(
            chat = msg.chat.id.0,
            message = msg.id.0,
            "stale_edit_ignored"
        );
        return Ok(());
    }
    moderate(&bot, &state, &msg, true).await;
    Ok(())
}

/// Whether `msg` is too old for a member to have edited it at `now_unix`.
fn is_stale_edit(msg: &Message, now_unix: i64) -> bool {
    now_unix.saturating_sub(msg.date.timestamp()) > EDIT_WINDOW_SECS
}

/// Check one group message (or an edit of one) and act on the decision.
async fn moderate(bot: &Bot, state: &AppState, msg: &Message, edited: bool) {
    // The group's own posts: anonymous admins, auto-forwards from the linked
    // channel and comments made as that channel.
    if msg.is_automatic_forward() || chats::is_own_post(bot, state, msg).await {
        return;
    }
    let Some(sender) = actions::sender_of(msg) else {
        return; // a bot
    };
    if let Sender::User(user) = sender {
        if state.settings.exempt_admins && chats::is_admin(bot, state, msg.chat.id, user.id).await {
            return;
        }
    }

    let readable = readable_text(msg);
    let text = readable.as_deref();

    // Flood rules see every new message, including stickers and media without
    // text. An edit is not a new message: fixing a typo is not flooding.
    if !edited {
        if let Some(flood) = check_flood(state, msg, sender.id(), text) {
            actions::punish_flood(bot, state, msg.chat.id, &sender, flood).await;
            return;
        }
    }

    let visible = text.unwrap_or_default();
    let links = hidden_links(msg, visible);
    let sender_name = sender.profile_name();
    let incoming = Incoming {
        chat: msg.chat.id.0,
        sender: sender.id(),
        message_id: msg.id.0,
        facts: MessageFacts {
            text: visible,
            hidden_links: &links,
            inline_keyboard: has_inline_keyboard(msg),
            has_link: has_link_entity(msg),
            forwarded: is_forwarded(msg),
            sender_name: &sender_name,
        },
        edited,
    };
    let decision = state.shield().inspect(&incoming, Instant::now());

    let Verdict::Spam { score, reason } = decision.verdict else {
        if decision.newly_trusted {
            tracing::debug!(
                chat = incoming.chat,
                user = incoming.sender,
                "member_trusted"
            );
        }
        return;
    };
    tracing::info!(
        chat = incoming.chat,
        user = incoming.sender,
        score = score,
        reason = reason.as_str(),
        also_deleted = decision.also_delete.len(),
        edited,
        dry_run = state.settings.dry_run,
        "spam_detected"
    );
    if state.settings.dry_run {
        return;
    }

    let mut doomed = vec![msg.id.0];
    doomed.extend(decision.also_delete);
    let punishes = state.settings.action != Action::DeleteOnly;
    if punishes && state.settings.cleanup_on_ban {
        // The spammer's other recent messages go too.
        let recent = state.shield().recent_from(incoming.chat, incoming.sender);
        doomed.extend(recent);
    }
    doomed.sort_unstable();
    doomed.dedup();
    let deleted = doomed.len();
    actions::delete_all(bot, msg.chat.id, doomed).await;
    actions::punish_spammer(bot, state.settings.action, msg.chat.id, &sender).await;
    let incident = Incident {
        chat: &msg.chat,
        sender: &sender,
        text: visible,
        reason,
        score,
        deleted,
        edited,
    };
    reports::send(bot, state, incident).await;
}

/// Joins seen as `chat_member` updates (large groups may hide join messages).
pub async fn on_chat_member(
    bot: Bot,
    update: ChatMemberUpdated,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let joined =
        !update.old_chat_member.kind.is_present() && update.new_chat_member.kind.is_present();
    let user = &update.new_chat_member.user;
    if joined && !user.is_bot && chat_allowed(&bot, &state, update.chat.id).await {
        on_join(&bot, &state, &update.chat, user, None).await;
    }
    Ok(())
}

/// Remember the join for the newcomer rule and, the first time the join is
/// seen, judge the newcomer's profile: an ad in the name or bio gets the
/// configured action and a report without waiting for a message. The
/// "joined" `notice` of such a member is deleted, whichever sighting
/// judged it, because the notice itself shows the ad to the whole chat.
async fn on_join(bot: &Bot, state: &AppState, chat: &Chat, user: &User, notice: Option<MessageId>) {
    let (chat_id, user_id) = (chat.id.0, user.id.0 as i64);
    let first = state.shield().joined(chat_id, user_id, Instant::now());
    let reason = if first {
        judge_profile(bot, state, chat_id, user).await
    } else {
        None
    };
    let ad = reason.is_some() || state.shield().joined_with_profile_ad(chat_id, user_id);
    if !ad || state.settings.dry_run {
        if let Some(reason) = reason {
            log_profile_ad(state, chat_id, user_id, reason);
        }
        return;
    }
    if let Some(id) = notice {
        actions::delete_all(bot, chat.id, [id.0]).await;
    }
    let Some(reason) = reason else {
        return; // judged and punished on the other sighting
    };
    log_profile_ad(state, chat_id, user_id, reason);
    let sender = Sender::User(user);
    actions::punish_spammer(bot, state.settings.action, chat.id, &sender).await;
    let profile = sender.profile_name();
    let incident = Incident {
        chat,
        sender: &sender,
        text: &profile,
        reason,
        score: 1.0,
        deleted: usize::from(notice.is_some()),
        edited: false,
    };
    reports::send(bot, state, incident).await;
}

/// The profile rule on a newcomer: the name first, then the bio, which
/// costs a request and is read only when the name passes.
async fn judge_profile(bot: &Bot, state: &AppState, chat: i64, user: &User) -> Option<Reason> {
    if !state.settings.block_profile_ads {
        return None;
    }
    let (user_id, name) = (user.id.0 as i64, Sender::User(user).profile_name());
    if let Some(reason) = state.shield().judge_profile(chat, user_id, &name, None) {
        return Some(reason);
    }
    if state.shield().is_trusted(chat, user_id) {
        return None;
    }
    let bio = match bot.get_chat(user.id).await {
        Ok(full) => full.bio().map(str::to_owned),
        Err(e) => {
            tracing::debug!(error = %e, user = user_id, "bio_unavailable");
            None
        }
    };
    let bio = bio?;
    state
        .shield()
        .judge_profile(chat, user_id, &name, Some(&bio))
}

fn log_profile_ad(state: &AppState, chat: i64, user: i64, reason: Reason) {
    tracing::info!(
        chat,
        user,
        score = 1.0,
        reason = reason.as_str(),
        on_join = true,
        dry_run = state.settings.dry_run,
        "spam_detected"
    );
}

/// Delete a "joined" / "left" notice when configured.
async fn delete_service_message(bot: &Bot, state: &AppState, msg: &Message) {
    if state.settings.delete_service_messages && !state.settings.dry_run {
        actions::delete_all(bot, msg.chat.id, [msg.id.0]).await;
    }
}

/// Private chat: answer /start, /help and /status so admins can verify it.
async fn on_private_message(bot: &Bot, msg: &Message, state: &AppState) -> ResponseResult<()> {
    let Some(text) = msg.text() else {
        return Ok(());
    };
    if text.starts_with("/start") || text.starts_with("/help") {
        bot.send_message(msg.chat.id, START_TEXT).await?;
    } else if text.starts_with("/status") {
        // Only the configured owner may see the bot's configuration: the
        // threshold and limits would help a spammer tune around them.
        let from_owner = msg
            .from
            .as_ref()
            .is_some_and(|u| state.settings.is_owner(u.id.0 as i64));
        let text = if from_owner {
            status_text(state)
        } else {
            STATUS_FOR_OTHERS.to_owned()
        };
        bot.send_message(msg.chat.id, text).await?;
    }
    Ok(())
}

/// Enforce the chat allowlist before any work (including reading text), so
/// the bot ignores — and optionally leaves — chats it was not authorised for.
async fn chat_allowed(bot: &Bot, state: &AppState, chat: ChatId) -> bool {
    if state.settings.chat_allowed(chat.0) {
        return true;
    }
    if state.settings.leave_unknown_chats {
        match bot.leave_chat(chat).await {
            Ok(_) => tracing::info!(chat = chat.0, "left_unauthorized_chat"),
            Err(e) => tracing::warn!(error = %e, chat = chat.0, "leave_failed"),
        }
    } else if state.first_sight_of_unknown(chat.0) {
        // Once per chat: how an owner without a list finds their group's ID.
        tracing::info!(
            chat = chat.0,
            "chat_not_allowed (add it to ANTISPAM_ALLOWED_CHATS)"
        );
    }
    false
}

fn check_flood(
    state: &AppState,
    msg: &Message,
    sender_id: i64,
    text: Option<&str>,
) -> Option<FloodAction> {
    let incoming = IncomingMessage {
        chat_id: msg.chat.id.0,
        sender_id,
        message_id: msg.id.0,
        text,
        media_group_id: msg.media_group_id().map(|g| g.0.as_str()),
    };
    let at = sent_at(msg, clock_anchor());
    match state.flood().check(incoming, at) {
        FloodVerdict::Allow => None,
        FloodVerdict::Flood {
            reason,
            message_ids,
            mute_for,
            strike,
        } => Some(FloodAction {
            reason,
            message_ids,
            mute_for,
            strike,
        }),
    }
}

/// One moment on both clocks, taken once: the monotonic one the flood rules
/// run on and Unix seconds, which message dates use.
fn clock_anchor() -> (Instant, i64) {
    static ANCHOR: OnceLock<(Instant, i64)> = OnceLock::new();
    *ANCHOR.get_or_init(|| (Instant::now(), trust::unix_now()))
}

/// When `msg` was sent, on the clock the flood rules run on: its date placed
/// relative to `anchor`. Telegram hands over everything written while the
/// bot was down or offline in one burst; judged by arrival time, a member's
/// ordinary messages from those minutes would look like a flood and get them
/// muted. The gap between two messages is the gap between their dates,
/// whenever they are handled.
fn sent_at(msg: &Message, (anchor, anchor_unix): (Instant, i64)) -> Instant {
    let offset = msg.date.timestamp().saturating_sub(anchor_unix);
    let span = Duration::from_secs(offset.unsigned_abs());
    if offset >= 0 {
        anchor.checked_add(span).unwrap_or(anchor)
    } else {
        // Older than the machine's clock can express: as old as it gets.
        anchor.checked_sub(span).unwrap_or(anchor)
    }
}

/// What a person reads in `msg`: its text or caption, else the words of a
/// poll, checklist, venue or contact. Spammers put ads there because
/// filters that look at text alone never see them.
fn readable_text(msg: &Message) -> Option<Cow<'_, str>> {
    if let Some(text) = msg.text().or_else(|| msg.caption()) {
        return Some(Cow::Borrowed(text));
    }
    let parts: Vec<&str> = if let Some(poll) = msg.poll() {
        std::iter::once(poll.question.as_str())
            .chain(poll.options.iter().map(|o| o.text.as_str()))
            .collect()
    } else if let Some(list) = msg.checklist() {
        std::iter::once(list.title.as_str())
            .chain(list.tasks.iter().map(|t| t.text.as_str()))
            .collect()
    } else if let Some(venue) = msg.venue() {
        vec![venue.title.as_str(), venue.address.as_str()]
    } else {
        let contact = msg.contact()?;
        std::iter::once(contact.first_name.as_str())
            .chain(contact.last_name.as_deref())
            .collect()
    };
    Some(Cow::Owned(parts.join("\n")))
}

fn entities(msg: &Message) -> &[teloxide::types::MessageEntity] {
    msg.entities()
        .or_else(|| msg.caption_entities())
        .unwrap_or_default()
}

/// Targets of links hidden under words; links already visible are skipped.
fn hidden_links(msg: &Message, visible: &str) -> Vec<String> {
    entities(msg)
        .iter()
        .filter_map(|entity| match &entity.kind {
            MessageEntityKind::TextLink { url } => Some(url.as_str()),
            _ => None,
        })
        .filter(|url| !visible.contains(url))
        .map(str::to_owned)
        .collect()
}

/// Whether Telegram marked a link in the text.
fn has_link_entity(msg: &Message) -> bool {
    entities(msg).iter().any(|entity| {
        matches!(
            entity.kind,
            MessageEntityKind::Url | MessageEntityKind::TextLink { .. }
        )
    })
}

/// Forwarded, or replying with a quote from another chat, or a story.
fn is_forwarded(msg: &Message) -> bool {
    let external_reply = match &msg.kind {
        MessageKind::Common(common) => common.external_reply.is_some(),
        _ => false,
    } || polling::quoted_another_chat(msg.chat.id.0, msg.id.0);
    msg.forward_origin().is_some() || external_reply || msg.story().is_some()
}

/// Inline buttons on a message that did not come through an inline bot.
fn has_inline_keyboard(msg: &Message) -> bool {
    msg.via_bot.is_none()
        && msg
            .reply_markup()
            .is_some_and(|markup| markup.inline_keyboard.iter().any(|row| !row.is_empty()))
}

fn status_text(state: &AppState) -> String {
    let settings = &state.settings;
    let threshold = settings
        .threshold
        .unwrap_or_else(|| state.shield().model().threshold);
    let allowed = match &settings.allowed_chats {
        None => "all chats".to_string(),
        Some(set) if set.is_empty() => "none yet (see chat_not_allowed in the log)".to_string(),
        Some(set) => format!("{} chat(s)", set.len()),
    };
    let flood = &settings.flood;
    let flood_line = if flood.enabled {
        format!(
            ">{} msgs/{}s, {} repeats/{}s",
            flood.max_messages,
            flood.rate_window.as_secs(),
            flood.max_duplicates,
            flood.duplicate_window.as_secs()
        )
    } else {
        "off".to_string()
    };
    let trust_line = match settings.trust.after_messages {
        0 => "off (everyone is checked)".to_string(),
        n => format!(
            "after {n} clean messages of {}+ chars, {}",
            settings.trust.min_chars,
            match settings.trust.expires_after {
                Some(ttl) => format!("lapses after {} silent days", ttl.as_secs() / 86_400),
                None => "never lapses".to_string(),
            }
        ),
    };
    let storage = match &settings.data_dir {
        Some(dir) => dir.display().to_string(),
        None => "memory (resets on restart)".to_string(),
    };
    let on_off = |on: bool| if on { "on" } else { "off" };
    let learned = state.shield().learned_spam();
    let reports = match (settings.report_chat, settings.owner_id) {
        (Some(chat), _) => format!("chat {chat}"),
        (None, Some(_)) => "owner (private)".to_string(),
        (None, None) => "off (set ANTISPAM_OWNER_ID or ANTISPAM_REPORT_CHAT)".to_string(),
    };
    let opt_in = [
        (!settings.blocked_scripts.is_empty(), "blocked_scripts"),
        (!settings.stop_words.is_empty(), "stop_words"),
        (settings.block_forwards, "forwards"),
        (settings.link_limit > 0, "link_limit"),
        (settings.mention_limit > 0, "mention_limit"),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, name)| *name)
    .collect::<Vec<_>>()
    .join(", ");
    format!(
        "🛡 Anti-Spam Shield\nthreshold: {threshold:.2} (model from {} chars)\naction: {:?}\n\
         dry_run: {}\njob_offers: {}\nprofile_ads: {}\nnewcomer_links: {}\ncampaigns: {}\nrepeat_limit: {}\n\
         bot_mentions: {}\nmixed_script_words: {}\nemoji_limit: {}\nopt_in: {}\n\
         learned_spam: {learned}\nwarn_limit: {}\nreports: {reports}\n\
         trust: {trust_line}\nstorage: {storage}\nexempt_admins: {}\nallowed_chats: {allowed}\n\
         leave_unknown_chats: {}\nflood: {flood_line}",
        settings.model_min_chars,
        settings.action,
        settings.dry_run,
        on_off(settings.block_job_offers),
        on_off(settings.block_profile_ads),
        on_off(settings.block_newcomer_links),
        on_off(settings.block_campaigns),
        settings.repeat_limit,
        on_off(settings.block_bot_mentions),
        settings.mixed_script_words,
        settings.emoji_limit,
        if opt_in.is_empty() { "none" } else { &opt_in },
        settings.warn_limit,
        settings.exempt_admins,
        settings.leave_unknown_chats,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(content: serde_json::Value) -> Message {
        let mut json = serde_json::json!({
            "message_id": 1, "date": 1,
            "chat": {"id": -1001, "type": "supergroup", "title": "g"},
            "from": {"id": 5, "is_bot": false, "first_name": "S"}
        });
        json.as_object_mut()
            .unwrap()
            .extend(content.as_object().unwrap().clone());
        serde_json::from_str(&json.to_string()).unwrap()
    }

    #[test]
    fn a_backlog_delivered_at_once_is_not_a_flood() {
        // Arrange: eight messages written 3 s apart, all handled at once.
        use telegram_antispam_shield::flood::{FloodConfig, FloodGuard};
        let anchor = (Instant::now(), 1_800_000_000);
        let mut guard = FloodGuard::new(FloodConfig::default());

        // Act
        let verdicts: Vec<FloodVerdict> = (0..8)
            .map(|i| {
                let date = anchor.1 - 3 * (7 - i);
                let msg = message(serde_json::json!({"message_id": i, "date": date}));
                let incoming = IncomingMessage {
                    chat_id: msg.chat.id.0,
                    sender_id: 5,
                    message_id: msg.id.0,
                    text: None,
                    media_group_id: None,
                };
                guard.check(incoming, sent_at(&msg, anchor))
            })
            .collect();

        // Assert
        assert!(verdicts.iter().all(|v| *v == FloodVerdict::Allow));
    }

    #[test]
    fn the_gap_between_messages_is_the_gap_between_their_dates() {
        let anchor = (Instant::now(), 1_800_000_000);
        let earlier = message(serde_json::json!({"date": anchor.1 - 4}));
        let later = message(serde_json::json!({"date": anchor.1 + 6}));

        let gap = sent_at(&later, anchor).duration_since(sent_at(&earlier, anchor));

        assert_eq!(gap, Duration::from_secs(10));
    }

    #[test]
    fn an_edit_of_a_message_from_months_ago_is_stale() {
        // Arrange: nobody edited the message, yet Telegram reports an "edit".
        let posted = 1_800_000_000;
        let msg = message(serde_json::json!({"date": posted, "text": "https://example.com"}));

        // Act
        let stale = is_stale_edit(&msg, posted + 200 * 24 * 60 * 60);

        // Assert
        assert!(stale);
    }

    #[test]
    fn an_edit_within_telegrams_48_hours_is_judged() {
        let posted = 1_800_000_000;
        let msg = message(serde_json::json!({"date": posted}));

        assert!(!is_stale_edit(&msg, posted + 48 * 60 * 60));
        assert!(!is_stale_edit(&msg, posted + EDIT_WINDOW_SECS));
        assert!(is_stale_edit(&msg, posted + EDIT_WINDOW_SECS + 1));
    }

    #[test]
    fn words_outside_text_are_read_too() {
        // Arrange
        let checklist = message(serde_json::json!({"checklist": {
            "title": "EARN 500$ A DAY, write @promo_bot",
            "tasks": [{"id": 1, "text": "t.me/+invite"}]
        }}));
        let poll = message(serde_json::json!({"poll": {
            "id": "1", "question": "Free crypto?", "total_voter_count": 0,
            "is_closed": false, "is_anonymous": true, "type": "regular",
            "allows_multiple_answers": false,
            "options": [{"text": "yes t.me/x", "voter_count": 0}]
        }}));
        let sticker_free = message(serde_json::json!({"text": "plain"}));

        // Act
        let from_checklist = readable_text(&checklist);
        let from_poll = readable_text(&poll);

        // Assert
        assert_eq!(
            from_checklist.as_deref(),
            Some("EARN 500$ A DAY, write @promo_bot\nt.me/+invite")
        );
        assert_eq!(from_poll.as_deref(), Some("Free crypto?\nyes t.me/x"));
        assert_eq!(readable_text(&sticker_free).as_deref(), Some("plain"));
    }
}
