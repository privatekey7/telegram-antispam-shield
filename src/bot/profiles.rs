//! Reading members' public profiles, and learning from those of banned ones
//! (see ADR 0013).

use teloxide::prelude::*;
use teloxide::types::{Chat, ChatFullInfo, ChatFullInfoKind, ChatId, Recipient, User, UserId};

use telegram_antispam_shield::links;
use telegram_antispam_shield::moderation::{Profile, Reason};

use super::actions::Sender;
use super::{chats, AppState};

/// What a member shows about themselves, as far as the bot has read it.
#[derive(Default)]
pub struct MemberProfile {
    name: String,
    bio: Option<String>,
    /// The channel shown in the profile: title, `@username`, description.
    channel: Option<String>,
}

impl MemberProfile {
    fn as_facts(&self) -> Profile<'_> {
        Profile {
            name: &self.name,
            bio: self.bio.as_deref(),
            channel: self.channel.as_deref(),
        }
    }

    /// Everything read, for the report: name, bio and channel on their own
    /// lines.
    pub fn text(&self) -> String {
        [
            Some(self.name.as_str()),
            self.bio.as_deref(),
            self.channel.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
    }
}

/// Judge the profile of `user`, who just joined `chat`: the name first, then
/// the bio, then the channel. Each further step costs a request and is taken
/// only when the ones before it pass.
pub async fn judge(
    bot: &Bot,
    state: &AppState,
    chat: i64,
    user: &User,
) -> Option<(Reason, MemberProfile)> {
    if !state.settings.block_profile_ads {
        return None;
    }
    let user_id = user.id.0 as i64;
    let judged = |profile: &MemberProfile| {
        state
            .shield()
            .judge_profile(chat, user_id, &profile.as_facts())
    };
    let mut profile = MemberProfile {
        name: Sender::User(user).profile_name(),
        ..MemberProfile::default()
    };
    if let Some(reason) = judged(&profile) {
        return Some((reason, profile));
    }
    if state.shield().is_trusted(chat, user_id) {
        return None;
    }
    let (bio, channel) = read_bio(bot, user.id).await;
    profile.bio = bio;
    if let Some(reason) = judged(&profile) {
        return Some((reason, profile));
    }
    profile.channel = Some(read_channel(bot, channel?).await);
    judged(&profile).map(|reason| (reason, profile))
}

/// `user` was banned in `chat`, by the bot or by an admin: remember the
/// sites, channels and bots their profile advertises.
pub async fn learn_from_ban(bot: &Bot, state: &AppState, chat: ChatId, user: &User) {
    let user_id = user.id.0 as i64;
    if !state.shield().ban_teaches(chat.0, user_id) {
        return;
    }
    let (bio, channel) = read_bio(bot, user.id).await;
    let mut text = bio.unwrap_or_default();
    if let Some(channel) = channel {
        text.push('\n');
        text.push_str(&read_channel(bot, channel).await);
    }
    let mut found = links::destinations(&text);
    if found.is_empty() {
        return;
    }
    // A spammer may name the group or its admins; its members do too.
    for own in chats::own_accounts(bot, state, chat).await {
        found.remove(&own);
    }
    let learned = state.shield().learn_from_ban(chat.0, user_id, &found);
    tracing::info!(chat = chat.0, user = user_id, learned, "ban_lesson");
}

/// The bio of `user` and the channel shown in their profile.
async fn read_bio(bot: &Bot, user: UserId) -> (Option<String>, Option<Chat>) {
    match bot.get_chat(user).await {
        Ok(full) => (full.bio().map(str::to_owned), personal_channel(full)),
        Err(e) => {
            tracing::debug!(error = %e, user = user.0, "bio_unavailable");
            (None, None)
        }
    }
}

fn personal_channel(full: ChatFullInfo) -> Option<Chat> {
    match full.kind {
        ChatFullInfoKind::Private(private) => private.personal_chat.map(|channel| *channel),
        ChatFullInfoKind::Public(_) => None,
    }
}

/// Title, `@username` and description of `channel`. The bot is no member of
/// it, so the description can be asked for by username only.
async fn read_channel(bot: &Bot, channel: Chat) -> String {
    let title = channel.title().unwrap_or_default();
    let Some(username) = channel.username().map(|name| format!("@{name}")) else {
        return title.to_owned();
    };
    let description = match bot
        .get_chat(Recipient::ChannelUsername(username.clone()))
        .await
    {
        Ok(full) => full.description().unwrap_or_default().to_owned(),
        Err(e) => {
            tracing::debug!(error = %e, channel = channel.id.0, "channel_unavailable");
            String::new()
        }
    };
    format!("{title} {username}\n{description}")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_channel_is_found() {
        // Arrange: a `getChat` answer for a person.
        let full: ChatFullInfo = serde_json::from_str(
            r#"{"id": 5, "type": "private", "first_name": "Anna", "bio": "hi",
                "accent_color_id": 0, "max_reaction_count": 11,
                "accepted_gift_types": {"unlimited_gifts": true, "limited_gifts": true,
                    "unique_gifts": true, "premium_subscription": true},
                "personal_chat": {"id": -1005, "type": "channel", "title": "Shop",
                    "username": "example_shop"}}"#,
        )
        .unwrap();

        // Act
        let channel = personal_channel(full);

        // Assert
        let username = channel.as_ref().and_then(|c| c.username());
        assert_eq!(username, Some("example_shop"));
    }

    #[test]
    fn a_report_shows_what_was_read() {
        let profile = MemberProfile {
            name: "Anna @anna".into(),
            bio: None,
            channel: Some("Shop @example_shop\nhttps://shop.example/1".into()),
        };

        assert_eq!(
            profile.text(),
            "Anna @anna\nShop @example_shop\nhttps://shop.example/1"
        );
    }
}
