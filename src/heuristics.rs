//! Fast, high-precision rules that run before the ML model.
//!
//! Heuristics must have a very low false-positive rate: anything ambiguous is
//! left to the model. Three rules exist today:
//!
//! * Telegram invite links, a near-universal spam signal in public groups.
//! * Job and income offers ("remote work, 300$ a day, DM me"). Real community
//!   chats do not recruit in the open; such offers go to private messages.
//! * Ads in a member's profile: adult content or links in the name, adult
//!   content or invites in the bio, a storefront in the bio or in the
//!   channel shown in the profile. Such accounts often never write: their
//!   "joined the group" notice is the ad.

use regex::Regex;
use std::sync::LazyLock;

use crate::meta::{self, Script};

/// Telegram private-group invite links on every Telegram domain
/// (`t.me/+...`, `telegram.me/+...`, `telegram.dog/joinchat/...`), the
/// `tg://join` deep link, and copies with a space around the dot or slash
/// (`t. me/+...`). The `+` form needs an invite hash after it, so a spaced
/// "it. Me/+1" is not a link. The domain must start a word: `chat.me/+abcd`
/// and `support.me/+1234` are other sites.
static INVITE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        \b(t|telegram)\s?\.\s?(me|dog)\s?/\s?(\+[\w-]{4,}|joinchat)
      | tg:\s?//\s?join\?invite=
        ",
    )
    .expect("invite-link regex is valid")
});

/// A web or Telegram link, including spaced-out ones (`https ://`).
static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(https?\s*:\s*//|\bt\.me/|\btelegram\.(me|dog)/|\btg://|\bwww\.)")
        .expect("link regex is valid")
});

/// Wording that offers work or income. On its own this is not enough
/// ("I hate remote work"), so a job offer also needs pay or a contact request.
///
/// Verbs that also mean "it started working" (`заработало`, `заработать`) are
/// left out on purpose: they are everyday words in tech chats.
static JOB_TERMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        удал[её]нн\w*\s+(работ|подработ|заработ|занятост|ваканси|должност)
      | работ\w*\s+(на|из)\s+дом
      | подработ
      | ваканси
      | требу(ется|ются)\s+(сотрудник|работник|менеджер|помощник|люди|курьер|оператор|модератор)
      | (набира[юе]м?|набор)\s+(в\s+команду|сотрудник|работник|людей|персонал)
      | \bзаработ(ок|ка|ку|ком)\b
      | зарабатыва
      | (пассивн|стабильн|дополнительн)\w*\s+доход
      | доход\w*\s+от\s+\d
      | без\s+опыта
      | remote\s+(work|job|position|employment|opportunit)
      | work(ing)?\s+from\s+home
      | part[\s-]?time\s+(job|work|position)
      | side\s+(income|hustle|job)
      | (passive|extra|stable)\s+income
      | (we\s+are|we're|now)\s+hiring
      | job\s+(offer|opportunit)
      | \bvacanc(y|ies)\b
      | no\s+experience\s+(is\s+)?(needed|required|necessary)
      | \bearn(ing)?\s+(money|income|\$|up\s+to|from|\d)
      | make\s+(money|\$\s*\d)
        ",
    )
    .expect("job-terms regex is valid")
});

/// An amount of money: `300$`, `$300`, `5000 руб`, `50к в месяц`, `100 usdt`.
static PAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        [$€₽]\s*\d
      | \d[\d\s.,]*\s*([$€₽]|usdt?\b|eur\b|руб|р\.|долл|dollars?\b|bucks\b)
      | \d+\s*(к|k|тыс\w*)\s+(в|за|per|a)\s
        ",
    )
    .expect("pay regex is valid")
});

/// A request to move the conversation to private messages.
static CONTACT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        пиш(и|ите)\s+(в\s+)?(лс|л\.с|личк|личн|директ|мне)
      | \b(в|во)\s+(лс|личк\w*|личные)
      | подробност\w*\s+(у|в|по)\s
      | за\s+подробност
      | ставь(те)?\s+\+
      | \b(dm|pm|inbox|message|text|write|contact)\s+(me|us)\b
      | \bin\s+(dm|pm|private)\b
      | \b(dm|pm)\s+for\b
      | send\s+(me\s+)?an?\s+(dm|pm|message)
        ",
    )
    .expect("contact regex is valid")
});

/// Adult-content advertising, the usual payload of a spammer's name or bio
/// ("🔞 раздеватор по фото", "nudes", "эскорт"). Real members of a tech or
/// community chat do not put these words in their profile.
static ADULT_AD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        🔞
      | \b18\s*\+
      | порн | porn
      | нюд[сз] | \bnudes?\b | nudify | undress
      | раздева | раздеть | раздену
      | интим
      | эскорт | \bescort
      | only\s*fans
      | \bxxx\b
      | \bsex | секс
      | шлюх | проститу
      | вебкам | \bwebcam
      | хентай | hentai
      | \bnsfw\b
        ",
    )
    .expect("adult-ad regex is valid")
});

/// Whether a member's name (and `@username`) advertises: adult content, a
/// link or an invite. Seen before the member writes anything, so the rule
/// sticks to wording a real name never has.
pub fn is_profile_ad(name: &str) -> bool {
    let name = crate::text::fold(name);
    ADULT_AD.is_match(&name) || contains_link(&name) || is_invite_link(&name)
}

/// Whether a member's bio advertises: adult content or a private-group
/// invite. Ordinary links stay allowed: people link their channel or site.
pub fn is_bio_ad(bio: &str) -> bool {
    let bio = crate::text::fold(bio);
    ADULT_AD.is_match(&bio) || is_invite_link(&bio)
}

/// Chinese card-shop platforms (发卡网), where resellers sell accounts and
/// keys, by address and by name. Each seller's shop is a page there.
static SHOP_PLATFORM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(ldxp|wzyp)\.cn\b|发卡网|自动发卡|链动小铺")
        .expect("shop-platform regex is valid")
});

/// Whether a bio or a channel's description is a storefront: a shop on a
/// known platform, or a link next to text in one of `scripts`, writing the
/// chat's members do not use. Neither the script nor a link is enough on its
/// own: a member may well be Chinese, and members do link their channels.
/// Links to sites where everyone has a page (GitHub, YouTube) do not count.
pub fn is_storefront(text: &str, scripts: &[Script]) -> bool {
    let text = crate::text::fold(text);
    SHOP_PLATFORM.is_match(&text)
        || (meta::blocked_script(&text, scripts).is_some()
            && (is_invite_link(&text) || !crate::links::links(&text).is_empty()))
}

/// Whether `text` contains a Telegram private-group invite link.
pub fn is_invite_link(text: &str) -> bool {
    INVITE_LINK.is_match(text)
}

/// Whether `text` contains a link Telegram might not have marked as one.
pub fn contains_link(text: &str) -> bool {
    LINK.is_match(text)
}

/// Number of links in `text`.
pub fn link_count(text: &str) -> usize {
    LINK.find_iter(text).count()
}

/// Whether `text` offers work or income together with pay or a contact request.
pub fn is_job_offer(text: &str) -> bool {
    JOB_TERMS.is_match(text) && (PAY.is_match(text) || CONTACT.is_match(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_invite_links() {
        assert!(is_invite_link("join now t.me/+AbCdEf"));
        assert!(is_invite_link("https://t.me/joinchat/XYZ"));
        assert!(is_invite_link("https://telegram.me/+AbCdEf"));
        assert!(is_invite_link("telegram.dog/+AbCdEf"));
        assert!(is_invite_link("TELEGRAM.DOG/joinchat/XYZ"));
        assert!(is_invite_link("tg://join?invite=AbCdEf"));
        assert!(is_invite_link("заходи t. me/+AbCdEf"));
        assert!(is_invite_link("t.me /+AbCdEf"));
        assert!(is_invite_link("t.me/+79991234567"));
    }

    #[test]
    fn ignores_normal_text_and_public_links() {
        assert!(!is_invite_link("see our channel t.me/openchannel"));
        assert!(!is_invite_link("привет, как дела?"));
        assert!(!is_invite_link("telegram.me/openchannel"));
        assert!(!is_invite_link("I'll take it. Me/+1 for that"));
        assert!(!is_invite_link("https://support.me/+abcd1234"));
        assert!(!is_invite_link("chat.me/joinchat"));
        assert!(!is_invite_link("mytelegram.me/+abcd1234"));
    }

    #[test]
    fn finds_links_including_spaced_out_ones() {
        assert!(contains_link("https://claim.ondo-foundation.one/"));
        assert!(contains_link("смотри https ://lineascan .build"));
        assert!(contains_link("t.me/somechannel"));
        assert!(contains_link("telegram.dog/somechannel"));
        assert!(contains_link("tg://resolve?domain=somebot"));
        assert!(!contains_link("встретимся в 10:30, ок?"));
    }

    #[test]
    fn flags_job_offers() {
        let offers = [
            "Looking for people for remote work, 300$ per day, no experience needed, PM me",
            "Нужны люди на удалённую работу, 2-3 часа в день, от 1500 руб. Подробности у @hr_anna",
            "Удаленная работа! Доход от 50к в месяц, пишите в лс",
            "Требуются сотрудники, без опыта, обучение бесплатно. Пиши в личку",
            "Подработка для студентов, 3000р за смену, пишите мне",
            "Стабильный доход без вложений, ставьте + в комментариях",
            "We are hiring! Part-time job, earn $500 a week, DM me",
            "Work from home and earn up to 2000 USDT, message me for details",
            "Passive income opportunity, contact me in DM",
        ];
        for text in offers {
            assert!(is_job_offer(text), "should flag: {text}");
        }
    }

    #[test]
    fn flags_adult_ads_in_names() {
        let names = [
            "🔞 раздеватор по фото 🍌 EXAMPLE_PROMO",
            "Раздену любую девушку по фото",
            "Нюдсы бесплатно",
            "Free nudes here",
            "Sexy Anna",
            "Интим досуг 24/7",
            "Эскорт Москва",
            "OnlyFans leaks",
            "Марина 18+",
            "Porn",
            "Каналы t.me/freestuff",
            "Мой чат https://example.com",
            "Join t.me/+AbCdEf",
            "Ин\u{200B}тим",
        ];
        for name in names {
            assert!(is_profile_ad(name), "should flag: {name}");
        }
    }

    #[test]
    fn allows_ordinary_names() {
        let names = [
            "Artur",
            "AAA",
            "PrivateKey",
            "Дмитрий Секретарёв",
            "Сергей | Python dev",
            "Essex Dev",
            "Alex 2018",
            "Мария @masha_dev",
            "Nikita (ex-Yandex)",
            "Иван 🐍",
        ];
        for name in names {
            assert!(!is_profile_ad(name), "should allow: {name}");
        }
    }

    #[test]
    fn flags_adult_and_invite_bios_but_not_plain_links() {
        assert!(is_bio_ad("💋 Интим фото у меня в канале"));
        assert!(is_bio_ad("Заходи t.me/+AbCdEf"));
        assert!(!is_bio_ad("Backend dev, мой канал t.me/mychannel"));
        assert!(!is_bio_ad("💕 https://telegra.ph/-11-14-3145"));
    }

    #[test]
    fn flags_storefronts() {
        let texts = [
            "账号批发 https://shop.example/A1 https://t.me/example_shop",
            "低价会员 pay.example.cn/shop/1 客服 @example_bot",
            "工具分享 t.me/+AbCdEf",
            "my shop: https://pay.ldxp.cn/shop/1",
            "WZYP.CN/shop/1",
            "自动发卡 24h",
        ];
        for text in texts {
            assert!(is_storefront(text, &[Script::Chinese]), "{text}");
        }
    }

    #[test]
    fn a_script_or_a_link_alone_is_no_storefront() {
        let texts = [
            "程序员，喜欢开源",
            "程序员 https://github.com/someone",
            "联系 @someone",
            "Backend dev, мой канал t.me/mychannel",
            "учу 中文, канал t.me/mychannel",
            "エンジニア https://blog.example/me",
            "",
        ];
        for text in texts {
            assert!(!is_storefront(text, &[Script::Chinese]), "{text}");
        }
        assert!(!is_storefront("工具分享 https://t.me/example_shop", &[]));
    }

    #[test]
    fn ignores_everyday_talk_about_work() {
        let messages = [
            "У меня заработало, спасибо!",
            "Должно заработать после перезапуска, если нет — пиши в лс",
            "Ищем людей в команду на хакатон, пишите в лс",
            "Я на удалённой работе уже год, очень доволен",
            "Remote work is tiring, I miss the office",
            "What do you think about remote work?",
            "Купил сервер за 5$ в месяц, полёт нормальный",
            "DM me the logs and I will take a look",
            "Earned my first star on GitHub today",
        ];
        for text in messages {
            assert!(!is_job_offer(text), "should allow: {text}");
        }
    }
}
