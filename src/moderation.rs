//! Combines heuristics and the ML model into a single decision.

use std::borrow::Cow;

use crate::config::Settings;
use crate::heuristics;
use crate::meta;
use crate::model::Model;
use crate::text;

/// What the classifier knows about one message.
#[derive(Clone, Copy, Debug, Default)]
pub struct MessageFacts<'a> {
    /// Text or caption as the reader sees it.
    pub text: &'a str,
    /// Targets of links hidden under words (`text_link` entities).
    pub hidden_links: &'a [String],
    /// Inline buttons on a message from a person rather than an inline bot.
    /// Only automation (for example a business bot) can attach them.
    pub inline_keyboard: bool,
    /// Telegram marked a link in the text (`url` or `text_link` entity).
    pub has_link: bool,
    /// Forwarded, or quoting a message from another chat.
    pub forwarded: bool,
    /// The sender's full name and `@username`, or a channel's title: a
    /// member can rename themselves into an ad after joining.
    pub sender_name: &'a str,
}

/// What the bot knows about the sender in this chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    /// Earned trust (see [`crate::trust`]): content checks are skipped.
    pub trusted: bool,
    /// Joined recently and has not written a clean message yet.
    pub newcomer: bool,
}

impl<'a> MessageFacts<'a> {
    /// Facts for a plain text message.
    pub fn text(text: &'a str) -> Self {
        MessageFacts {
            text,
            ..MessageFacts::default()
        }
    }
}

/// Which rule marked a message as spam.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    InlineKeyboard,
    HiddenCharacters,
    InviteLink,
    /// The sender posted the same text several times within the history window.
    Repeated,
    /// Other accounts posted the same long text within the history window.
    Campaign,
    /// A link from someone who joined recently and has not talked yet.
    NewcomerLink,
    /// Resembles a message an admin marked with `/spam`.
    LearnedSpam,
    StopWord,
    BlockedScript,
    /// Nothing but a bot's `@username` (the trigger of business-bot spam).
    BotMention,
    /// Words mixing Cyrillic and Latin letters (homoglyphs).
    MixedScripts,
    TooManyEmoji,
    TooManyLinks,
    TooManyMentions,
    Forwarded,
    JobOffer,
    /// An ad in the sender's name, bio or channel (adult content, links,
    /// invites, a storefront).
    ProfileAd,
    /// The profile advertises what a banned member's profile did.
    LearnedProfile,
    Model,
}

impl Reason {
    /// Verdicts an admin's "not spam" on a similar message may overrule:
    /// judgement calls, unlike rules people never trip by accident.
    pub fn is_soft(self) -> bool {
        matches!(
            self,
            Reason::LearnedSpam
                | Reason::MixedScripts
                | Reason::TooManyEmoji
                | Reason::TooManyLinks
                | Reason::TooManyMentions
                | Reason::JobOffer
                | Reason::Model
        )
    }

    /// Stable name for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::InlineKeyboard => "inline_keyboard",
            Reason::HiddenCharacters => "hidden_characters",
            Reason::InviteLink => "telegram_invite_link",
            Reason::Repeated => "repeated_message",
            Reason::Campaign => "spam_campaign",
            Reason::NewcomerLink => "newcomer_link",
            Reason::LearnedSpam => "learned_spam",
            Reason::StopWord => "stop_word",
            Reason::BlockedScript => "blocked_script",
            Reason::BotMention => "bot_mention",
            Reason::MixedScripts => "mixed_scripts",
            Reason::TooManyEmoji => "too_many_emoji",
            Reason::TooManyLinks => "too_many_links",
            Reason::TooManyMentions => "too_many_mentions",
            Reason::Forwarded => "forwarded",
            Reason::JobOffer => "job_offer",
            Reason::ProfileAd => "profile_ad",
            Reason::LearnedProfile => "learned_profile",
            Reason::Model => "ml_model",
        }
    }
}

/// The outcome of classifying one message.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Message is allowed; do nothing.
    Allow,
    /// Message is spam. `score` is the confidence; `reason` is the trigger.
    Spam { score: f32, reason: Reason },
}

/// Classify a message using the configured heuristics and model.
///
/// Heuristics run first (fast, high precision). If none fire, the ML model
/// decides using the effective threshold. Rules and model see the text
/// without invisible characters, with styled letters folded to plain ones
/// and with hidden link targets appended.
/// Trusted senders only face the rules that have no false positives in
/// practice; the content and shape checks are for everyone else. Messages
/// shorter than `model_min_chars` without links skip the model: one or two
/// words carry too little signal ("лс", "всем привет").
pub fn classify(
    model: &Model,
    settings: &Settings,
    facts: &MessageFacts<'_>,
    standing: Standing,
) -> Verdict {
    let rule = |reason| Verdict::Spam { score: 1.0, reason };

    if settings.block_inline_keyboards && facts.inline_keyboard {
        return rule(Reason::InlineKeyboard);
    }
    if settings.block_hidden_characters && text::hides_characters_in_words(facts.text) {
        return rule(Reason::HiddenCharacters);
    }

    let content = classifier_input(facts);
    if settings.block_invite_links && heuristics::is_invite_link(&content) {
        return rule(Reason::InviteLink);
    }
    if standing.trusted {
        return Verdict::Allow;
    }
    if settings.block_profile_ads && heuristics::is_profile_ad(facts.sender_name) {
        return rule(Reason::ProfileAd);
    }
    if settings.block_forwards && facts.forwarded {
        return rule(Reason::Forwarded);
    }
    let content = content.trim();
    if content.is_empty() {
        return Verdict::Allow;
    }
    let has_link = facts.has_link || heuristics::contains_link(content);
    if settings.block_newcomer_links && standing.newcomer && has_link {
        return rule(Reason::NewcomerLink);
    }
    if let Some(reason) = shape_rule(settings, content, facts.text) {
        return rule(reason);
    }
    if settings.block_job_offers && heuristics::is_job_offer(content) {
        return rule(Reason::JobOffer);
    }
    if !has_link && content.chars().count() < settings.model_min_chars {
        return Verdict::Allow;
    }

    let (is_spam, score) = model.is_spam(content, settings.threshold);
    if is_spam {
        Verdict::Spam {
            score,
            reason: Reason::Model,
        }
    } else {
        Verdict::Allow
    }
}

/// What a new member's profile says, as far as the bot could read it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Profile<'a> {
    /// Full name with `@username`.
    pub name: &'a str,
    pub bio: Option<&'a str>,
    /// Title, `@username` and description of the channel in the profile.
    pub channel: Option<&'a str>,
}

/// Whether a new member's profile is an ad. The channel is only checked for
/// a storefront: ordinary channels do carry "18+" notes and invites. Trusted
/// members are not judged by their profile (see [`classify`]); the caller
/// skips them.
pub fn is_profile_spam(settings: &Settings, profile: &Profile<'_>) -> bool {
    let is_storefront = |text: &str| heuristics::is_storefront(text, &settings.profile_ad_scripts);
    settings.block_profile_ads
        && (heuristics::is_profile_ad(profile.name)
            || profile
                .bio
                .is_some_and(|bio| heuristics::is_bio_ad(bio) || is_storefront(bio))
            || profile.channel.is_some_and(is_storefront))
}

/// Opt-in word lists and the shape checks of [`meta`], in order of precision.
/// Emoji are counted in the `visible` text as sent: `content` has lost the
/// joiners that make several emoji one picture.
fn shape_rule(settings: &Settings, content: &str, visible: &str) -> Option<Reason> {
    let reached = |limit: usize, count: usize| limit > 0 && count >= limit;
    let has_stop_word = || {
        let lowered = content.to_lowercase();
        settings
            .stop_words
            .iter()
            .any(|w| lowered.contains(w.as_str()))
    };

    if !settings.stop_words.is_empty() && has_stop_word() {
        Some(Reason::StopWord)
    } else if meta::blocked_script(content, &settings.blocked_scripts).is_some() {
        Some(Reason::BlockedScript)
    } else if settings.block_bot_mentions && meta::is_bot_mention_only(content) {
        Some(Reason::BotMention)
    } else if reached(
        settings.mixed_script_words,
        meta::mixed_script_words(content),
    ) {
        Some(Reason::MixedScripts)
    } else if settings.emoji_limit > 0 && reached(settings.emoji_limit, meta::emoji_count(visible))
    {
        Some(Reason::TooManyEmoji)
    } else if reached(settings.link_limit, heuristics::link_count(content)) {
        Some(Reason::TooManyLinks)
    } else if reached(settings.mention_limit, meta::mention_count(content)) {
        Some(Reason::TooManyMentions)
    } else {
        None
    }
}

/// Visible text, folded (see [`text::fold`]), followed by hidden link targets.
fn classifier_input<'a>(facts: &MessageFacts<'a>) -> Cow<'a, str> {
    let visible = text::fold(facts.text);
    if facts.hidden_links.is_empty() {
        return visible;
    }
    let mut content = visible.into_owned();
    for link in facts.hidden_links {
        content.push(' ');
        content.push_str(link);
    }
    Cow::Owned(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(facts: &MessageFacts<'_>) -> Verdict {
        let model = Model::load_default().unwrap();
        classify(&model, &Settings::default(), facts, Standing::default())
    }

    fn reason_of(verdict: Verdict) -> Option<Reason> {
        match verdict {
            Verdict::Spam { reason, .. } => Some(reason),
            Verdict::Allow => None,
        }
    }

    #[test]
    fn obvious_spam_is_flagged() {
        let spam = "ЗАРАБОТОК ОТ 5000$ В ДЕНЬ! Пиши в личку @easymoney, доход гарантирован";
        assert!(matches!(
            check(&MessageFacts::text(spam)),
            Verdict::Spam { .. }
        ));
    }

    #[test]
    fn normal_message_is_allowed() {
        let ham = "Привет! Когда у нас созвон по проекту завтра?";
        assert_eq!(check(&MessageFacts::text(ham)), Verdict::Allow);
    }

    #[test]
    fn invite_link_is_flagged_by_heuristic() {
        let verdict = check(&MessageFacts::text("join t.me/+SecretInvite"));
        assert_eq!(reason_of(verdict), Some(Reason::InviteLink));
    }

    #[test]
    fn job_offer_is_flagged_by_heuristic() {
        let offer = "Looking for people for remote work, 300$ per day, PM me";
        assert_eq!(
            reason_of(check(&MessageFacts::text(offer))),
            Some(Reason::JobOffer)
        );
    }

    #[test]
    fn job_offer_rule_can_be_disabled() {
        let model = Model::load_default().unwrap();
        let settings = Settings {
            block_job_offers: false,
            ..Settings::default()
        };
        let offer = "Удалённая работа для всех, пишите в лс";
        let verdict = classify(
            &model,
            &settings,
            &MessageFacts::text(offer),
            Standing::default(),
        );
        assert_ne!(reason_of(verdict), Some(Reason::JobOffer));
    }

    #[test]
    fn an_ad_in_the_senders_name_is_spam() {
        let facts = MessageFacts {
            text: "Всем привет",
            sender_name: "🔞 раздеватор по фото 🍌",
            ..MessageFacts::default()
        };
        assert_eq!(reason_of(check(&facts)), Some(Reason::ProfileAd));
    }

    #[test]
    fn a_trusted_sender_is_not_judged_by_name() {
        let model = Model::load_default().unwrap();
        let facts = MessageFacts {
            text: "Всем привет",
            sender_name: "Sexy Anna",
            ..MessageFacts::default()
        };
        let standing = Standing {
            trusted: true,
            newcomer: false,
        };
        assert_eq!(
            classify(&model, &Settings::default(), &facts, standing),
            Verdict::Allow
        );
    }

    #[test]
    fn profile_rule_can_be_disabled() {
        let settings = Settings {
            block_profile_ads: false,
            ..Settings::default()
        };
        assert!(!is_profile_spam(
            &settings,
            &Profile {
                name: "🔞 nudes",
                bio: Some("интим"),
                channel: None
            }
        ));
        assert!(is_profile_spam(
            &Settings::default(),
            &Profile {
                name: "Anna",
                bio: Some("интим 18+"),
                channel: None
            }
        ));
        assert!(!is_profile_spam(
            &Settings::default(),
            &Profile {
                name: "Anna",
                bio: None,
                channel: None
            }
        ));
    }

    #[test]
    fn buttons_from_a_person_are_spam() {
        let facts = MessageFacts {
            text: "😉🍯 🙀🎵 🌺😁",
            inline_keyboard: true,
            ..MessageFacts::default()
        };
        assert_eq!(reason_of(check(&facts)), Some(Reason::InlineKeyboard));
    }

    #[test]
    fn buttons_without_text_are_spam() {
        let facts = MessageFacts {
            inline_keyboard: true,
            ..MessageFacts::default()
        };
        assert_eq!(reason_of(check(&facts)), Some(Reason::InlineKeyboard));
    }

    #[test]
    fn invisible_characters_inside_words_are_spam() {
        let text = "I’m tired of wearing th\u{200B}is dress... Tap below to see\u{200B} more";
        assert_eq!(
            reason_of(check(&MessageFacts::text(text))),
            Some(Reason::HiddenCharacters)
        );
    }

    #[test]
    fn hidden_invite_link_is_found() {
        let links = ["https://t.me/+SecretInvite".to_string()];
        let facts = MessageFacts {
            text: "Заходи к нам, тут интересно",
            hidden_links: &links,
            ..MessageFacts::default()
        };
        assert_eq!(reason_of(check(&facts)), Some(Reason::InviteLink));
    }

    #[test]
    fn empty_message_is_allowed() {
        assert_eq!(check(&MessageFacts::text(" \u{200B} ")), Verdict::Allow);
    }

    fn check_as(standing: Standing, facts: &MessageFacts<'_>) -> Verdict {
        let model = Model::load_default().unwrap();
        classify(&model, &Settings::default(), facts, standing)
    }

    #[test]
    fn trusted_member_may_post_a_bare_link() {
        let link =
            MessageFacts::text("https://docs.arbitrum.foundation/airdrop-eligibility-distribution");
        let trusted = Standing {
            trusted: true,
            ..Standing::default()
        };

        assert_eq!(check_as(trusted, &link), Verdict::Allow);
        assert!(
            matches!(check(&link), Verdict::Spam { .. }),
            "unknown sender"
        );
    }

    #[test]
    fn trusted_member_still_faces_zero_tolerance_rules() {
        let trusted = Standing {
            trusted: true,
            ..Standing::default()
        };
        let verdict = check_as(trusted, &MessageFacts::text("t.me/+SecretInvite"));
        assert_eq!(reason_of(verdict), Some(Reason::InviteLink));
    }

    #[test]
    fn trusted_member_cannot_post_invite_look_alikes() {
        let trusted = Standing {
            trusted: true,
            ..Standing::default()
        };
        for text in [
            "join telegram.me/+SecretInvite",
            "join telegram.dog/joinchat/SecretInvite",
            "tg://join?invite=SecretInvite",
            "join t. me/+SecretInvite",
            "join 𝐭.𝐦𝐞/+𝐒𝐞𝐜𝐫𝐞𝐭𝐈𝐧𝐯𝐢𝐭𝐞",
            "join ｔ．ｍｅ/+SecretInvite",
        ] {
            let verdict = check_as(trusted, &MessageFacts::text(text));
            assert_eq!(reason_of(verdict), Some(Reason::InviteLink), "{text}");
        }
    }

    #[test]
    fn styled_letters_do_not_hide_a_job_offer() {
        let offer = "𝐋𝐨𝐨𝐤𝐢𝐧𝐠 𝐟𝐨𝐫 𝐩𝐞𝐨𝐩𝐥𝐞 𝐟𝐨𝐫 𝐫𝐞𝐦𝐨𝐭𝐞 𝐰𝐨𝐫𝐤, 𝟑𝟎𝟎$ 𝐩𝐞𝐫 𝐝𝐚𝐲, 𝐏𝐌 𝐦𝐞";
        assert_eq!(
            reason_of(check(&MessageFacts::text(offer))),
            Some(Reason::JobOffer)
        );
    }

    #[test]
    fn styled_letters_do_not_hide_an_ad_in_the_name() {
        let facts = MessageFacts {
            text: "Всем привет",
            sender_name: "𝐒𝐞𝐱𝐲 𝐀𝐧𝐧𝐚",
            ..MessageFacts::default()
        };
        assert_eq!(reason_of(check(&facts)), Some(Reason::ProfileAd));
    }

    #[test]
    fn newcomer_link_is_spam() {
        let newcomer = Standing {
            newcomer: true,
            ..Standing::default()
        };
        let links = ["https://claim.dscvr.ink/".to_string()];
        let drainer = MessageFacts {
            text: "DSCVR залетаем клеймить дроп от старичка 22 года",
            hidden_links: &links,
            ..MessageFacts::default()
        };
        assert_eq!(
            reason_of(check_as(newcomer, &drainer)),
            Some(Reason::NewcomerLink)
        );
    }

    #[test]
    fn newcomer_without_link_is_judged_normally() {
        let newcomer = Standing {
            newcomer: true,
            ..Standing::default()
        };
        let hello = MessageFacts::text("Всем привет! Подскажите, где почитать правила чата?");
        assert_eq!(check_as(newcomer, &hello), Verdict::Allow);
    }

    fn check_with(settings: &Settings, facts: &MessageFacts<'_>) -> Verdict {
        let model = Model::load_default().unwrap();
        classify(&model, settings, facts, Standing::default())
    }

    #[test]
    fn short_messages_skip_the_model() {
        for short in ["лс", "0/2", "всем привет", "Напиши в лс"] {
            assert_eq!(check(&MessageFacts::text(short)), Verdict::Allow, "{short}");
        }
    }

    #[test]
    fn messages_with_links_meet_the_model_whatever_their_length() {
        let settings = Settings {
            model_min_chars: 1000,
            ..Settings::default()
        };
        let link =
            MessageFacts::text("https://docs.arbitrum.foundation/airdrop-eligibility-distribution");
        assert!(matches!(check_with(&settings, &link), Verdict::Spam { .. }));
    }

    #[test]
    fn bot_mention_trigger_is_spam() {
        assert_eq!(
            reason_of(check(&MessageFacts::text("@gjwgjglkewbot"))),
            Some(Reason::BotMention)
        );
    }

    #[test]
    fn homoglyph_words_are_spam() {
        // The "a" and "e" letters are Latin.
        let text = "Зaрaботок для всех, пишитe мнe прямо сейчас";
        assert_eq!(
            reason_of(check(&MessageFacts::text(text))),
            Some(Reason::MixedScripts)
        );
    }

    #[test]
    fn emoji_wall_is_spam() {
        let text = "🔥🔥🔥 Best Videos Here 🍓🍓🍓 Best Photos 👇👇👇👇";
        assert_eq!(
            reason_of(check(&MessageFacts::text(text))),
            Some(Reason::TooManyEmoji)
        );
        let stars = "⭐⭐⭐⭐⭐ Отзывы ⬇️⬇️⬇️ 🆓🆓 1️⃣";
        assert_eq!(
            reason_of(check(&MessageFacts::text(stars))),
            Some(Reason::TooManyEmoji)
        );
    }

    #[test]
    fn opt_in_checks_are_off_by_default() {
        let forwarded = MessageFacts {
            text: "Интересная статья про L2 решения, советую прочитать",
            forwarded: true,
            ..MessageFacts::default()
        };
        assert_eq!(check(&forwarded), Verdict::Allow);
        assert_eq!(
            check(&MessageFacts::text("Кто играет в казино по вечерам?")),
            Verdict::Allow
        );
    }

    #[test]
    fn opt_in_checks_work_when_enabled() {
        let settings = Settings {
            block_forwards: true,
            stop_words: vec!["казино".to_string()],
            blocked_scripts: vec![meta::Script::Chinese],
            ..Settings::default()
        };
        let forwarded = MessageFacts {
            forwarded: true,
            ..MessageFacts::default()
        };
        let cases = [
            (forwarded, Reason::Forwarded),
            (
                MessageFacts::text("Кто играет в Казино по вечерам?"),
                Reason::StopWord,
            ),
            (
                MessageFacts::text("有 至副堡 VX来 帮我收米一天赚几k"),
                Reason::BlockedScript,
            ),
        ];
        for (facts, expected) in cases {
            assert_eq!(reason_of(check_with(&settings, &facts)), Some(expected));
        }
    }
}
