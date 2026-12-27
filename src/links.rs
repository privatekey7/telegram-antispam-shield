//! Finding out where a profile sends people: the sites, channels and bots
//! named in a bio or a channel description.
//!
//! Each destination is reduced to one comparable key, so different spellings
//! of the same place match: `https://t.me/Shop`, `shop.t.me` and `@shop` all
//! become `@shop`; `https://www.Shop.cn/a/` becomes `shop.cn/a`. A site's key
//! keeps the exact page, because many shops share one host.

use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// A longer key is cut off here: nobody types one by hand, and stored keys
/// must stay small.
const MAX_KEY_CHARS: usize = 120;

/// A web address: with a scheme or `www.`, any host; without, only a host
/// under a common ending that is followed by a path, so `node.js`, `main.rs`
/// or "ок.да" are not addresses. Only characters a URL is typed with belong
/// to it, so Chinese text right behind a link stays out.
static WEB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        (?: https?\s*:\s*//\s*(?:www\.)? | \bwww\. )
        (?P<host> [a-z0-9\p{Cyrillic}-]+ (?:\.[a-z0-9\p{Cyrillic}-]+)+ ) (?: :\d+ )?
        (?P<path> [/?\#] [a-z0-9\p{Cyrillic}\-._~/?\#=&%+@:!$'()*,;]* )?
      | (?: ^ | [^a-z0-9\p{Cyrillic}_.@/-] )
        (?P<bare_host> (?:[a-z0-9\p{Cyrillic}-]+\.)+
            (?:com|net|org|ru|рф|su|by|kz|ua|uz|io|ai|cn|me|dog|cc|co|top|xyz|shop|store|
               site|online|club|pro|vip|info|biz|link|bio|app|dev|to|gg|ly|tv|im) )
        (?P<bare_path> / [a-z0-9\p{Cyrillic}\-._~/?\#=&%+@:!$'()*,;]+ )
        ",
    )
    .expect("web-address regex is valid")
});

/// `tg://resolve?domain=name`.
static DEEP_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\btg:\s?//\s?resolve\?domain=([a-z0-9_]+)").expect("deep-link regex is valid")
});

/// `@name`, but not the `@` of an e-mail address or a URL.
static MENTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9\p{Cyrillic}_.@/-])@([a-z][a-z0-9_]{3,31})\b")
        .expect("mention regex is valid")
});

/// Sites where people of every kind keep a page. A link there says nothing
/// about its owner, so it neither makes a profile an ad nor is learned.
const COMMON_SITES: [&str; 42] = [
    "anthropic.com",
    "apple.com",
    "asp.net",
    "behance.net",
    "bilibili.com",
    "chatgpt.com",
    "claude.ai",
    "discord.com",
    "discord.gg",
    "dribbble.com",
    "dzen.ru",
    "facebook.com",
    "github.com",
    "github.io",
    "gitlab.com",
    "google.com",
    "habr.com",
    "hh.ru",
    "huggingface.co",
    "instagram.com",
    "kaggle.com",
    "leetcode.com",
    "linkedin.com",
    "mail.ru",
    "medium.com",
    "ok.ru",
    "openai.com",
    "ozon.ru",
    "pinterest.com",
    "reddit.com",
    "rutube.ru",
    "spotify.com",
    "stackoverflow.com",
    "steamcommunity.com",
    "tiktok.com",
    "twitch.tv",
    "twitter.com",
    "vk.com",
    "wikipedia.org",
    "x.com",
    "yandex.ru",
    "youtube.com",
];
/// Short links of the sites above.
const COMMON_SHORT_LINKS: [&str; 3] = ["youtu.be", "vk.cc", "ya.ru"];

/// Accounts everyone may mention: Telegram's own and its built-in bots.
const COMMON_ACCOUNTS: [&str; 9] = [
    "@botfather",
    "@botnews",
    "@durov",
    "@premiumbot",
    "@spambot",
    "@stickers",
    "@telegram",
    "@wallet",
    "@tginfo",
];

/// First path segments on `t.me` that are not account names.
const TELEGRAM_PAGES: [&str; 17] = [
    "addemoji",
    "addlist",
    "addstickers",
    "addtheme",
    "boost",
    "confirmphone",
    "contact",
    "giftcode",
    "invoice",
    "joinchat",
    "login",
    "proxy",
    "setlanguage",
    "share",
    "socks",
    "stars",
    "nft",
];

/// Keys of the links in `text`: web pages and `t.me` addresses. Links to
/// [`COMMON_SITES`] and private invites (another rule's job) are left out.
pub fn links(text: &str) -> BTreeSet<String> {
    let text = crate::text::fold(text);
    let web = WEB.captures_iter(&text).filter_map(|found| {
        let host = found.name("host").or_else(|| found.name("bare_host"))?;
        let path = found.name("path").or_else(|| found.name("bare_path"));
        web_key(host.as_str(), path.map_or("", |p| p.as_str()))
    });
    let deep = DEEP_LINK
        .captures_iter(&text)
        .filter_map(|found| account_key(&found[1]));
    web.chain(deep).collect()
}

/// Keys of everything `text` sends people to: its [`links`] and the accounts
/// it mentions.
pub fn destinations(text: &str) -> BTreeSet<String> {
    let mut found = links(text);
    let folded = crate::text::fold(text);
    found.extend(
        MENTION
            .captures_iter(&folded)
            .filter_map(|mention| account_key(&mention[1])),
    );
    found
}

/// Key of the Telegram account `name` (with or without `@`), or `None` for
/// what cannot be one and for [`COMMON_ACCOUNTS`].
pub fn account_key(name: &str) -> Option<String> {
    let name = name.trim_start_matches('@').to_ascii_lowercase();
    let valid = (4..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let key = format!("@{name}");
    (valid && !COMMON_ACCOUNTS.contains(&key.as_str())).then_some(key)
}

fn web_key(host: &str, path: &str) -> Option<String> {
    let host = host.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if matches!(host, "t.me" | "telegram.me" | "telegram.dog") {
        return telegram_key(path);
    }
    if let Some(name) = host.strip_suffix(".t.me") {
        return account_key(name);
    }
    if is_common_site(host) {
        return None;
    }
    let page = path
        .split('#')
        .next()
        .unwrap_or_default()
        .trim_end_matches(|c: char| !c.is_alphanumeric());
    let key: String = format!("{host}{}", page.to_lowercase())
        .chars()
        .take(MAX_KEY_CHARS)
        .collect();
    Some(key)
}

fn telegram_key(path: &str) -> Option<String> {
    let mut segments = path
        .split(['/', '?', '#'])
        .filter(|segment| !segment.is_empty());
    let mut first = segments.next()?;
    if first == "s" {
        first = segments.next()?; // t.me/s/name: a channel's web preview
    }
    let name = first.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if TELEGRAM_PAGES.contains(&name.to_ascii_lowercase().as_str()) {
        return None;
    }
    account_key(name)
}

fn is_common_site(host: &str) -> bool {
    COMMON_SITES.iter().chain(&COMMON_SHORT_LINKS).any(|site| {
        host.strip_suffix(site)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<String> {
        destinations(text).into_iter().collect()
    }

    #[test]
    fn spellings_of_one_account_share_a_key() {
        let spellings = [
            "https://t.me/Example_Shop",
            "t.me/example_shop/15",
            "https://t.me/s/example_shop",
            "telegram.me/example_shop",
            "https://example_shop.t.me",
            "tg://resolve?domain=example_shop",
            "канал @Example_Shop.",
            "频道@example_shop",
            "ｔ.ｍｅ/example_shop",
        ];
        for text in spellings {
            // An underscore cannot be in a host name: that spelling is skipped.
            if text.contains(".t.me") {
                continue;
            }
            assert_eq!(keys(text), ["@example_shop"], "{text}");
        }
        assert_eq!(keys("https://exampleshop.t.me"), ["@exampleshop"]);
    }

    #[test]
    fn a_site_is_known_by_its_exact_page() {
        assert_eq!(keys("https://www.Shop.example/A1/"), ["shop.example/a1"]);
        assert_eq!(keys("pay.example.cn/shop/77"), ["pay.example.cn/shop/77"]);
        assert_eq!(keys("(https://shop.example)."), ["shop.example"]);
        assert_eq!(keys("https://shop.example:8080/x#top"), ["shop.example/x"]);
        assert_ne!(
            keys("https://shop.example/ann"),
            keys("https://shop.example/bob")
        );
    }

    #[test]
    fn text_right_behind_a_link_stays_out() {
        assert_eq!(
            keys("店:https://shop.example/77频道https://t.me/example_shop小铺"),
            ["@example_shop", "shop.example/77"]
        );
    }

    #[test]
    fn everyday_profiles_name_no_destination() {
        let bios = [
            "Backend dev: node.js, main.rs, Vue.js/Nuxt",
            "почта ivan@example.com",
            "https://github.com/someone и https://someone.github.io",
            "youtu.be/abc, vk.com/id1, https://m.youtube.com/@someone",
            "Пишите в @SpamBot",
            "t.me/+AbCdEf t.me/joinchat/XYZ t.me/addstickers/Cats t.me/c/123/4",
            "Люблю кофе.И котов",
            "",
        ];
        for bio in bios {
            assert_eq!(keys(bio), Vec::<String>::new(), "{bio}");
        }
    }

    #[test]
    fn a_look_alike_of_a_common_site_is_not_common() {
        assert_eq!(keys("https://notgithub.com/x"), ["notgithub.com/x"]);
    }

    #[test]
    fn mentions_are_not_links() {
        assert!(links("пишите @example_shop").is_empty());
        assert_eq!(links("t.me/example_shop").len(), 1);
    }

    #[test]
    fn keys_are_bounded() {
        let long = format!("https://shop.example/{}", "a".repeat(5000));

        assert_eq!(keys(&long)[0].chars().count(), MAX_KEY_CHARS);
    }
}
