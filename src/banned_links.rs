//! What bans teach the bot: the sites, channels and bots advertised in the
//! profiles of banned members (see ADR 0013).
//!
//! Spammers come back with new accounts, but the shop they advertise stays
//! the same. When a member is banned, the destinations in their profile are
//! remembered for that chat, and the next newcomer advertising one of them
//! is banned on joining, whatever language the profile is in.
//!
//! "Not spam" on a report clears a destination for good; undoing a ban by
//! hand forgets what that ban taught.

use std::collections::{BTreeSet, HashMap, VecDeque};

use crate::store::{LinkRecord, Store};

/// Destinations learned from one ban. A real profile names a few; more are
/// a try to fill the memory.
pub const MAX_PER_BAN: usize = 10;
/// Destinations kept per chat; the oldest are dropped first. At most about
/// 150 bytes each, so a full chat costs some 150 KB.
pub const MAX_PER_CHAT: usize = 1000;

/// Destinations per chat, mirrored to the [`Store`] if any.
pub struct BannedLinks {
    /// Oldest first.
    chats: HashMap<i64, VecDeque<LinkRecord>>,
    store: Option<Store>,
}

impl BannedLinks {
    /// Destinations loaded from `store`, or none without one.
    pub fn new(store: Option<Store>) -> BannedLinks {
        let rows = store.as_ref().map_or_else(Vec::new, |store| {
            store.links().unwrap_or_else(|e| {
                tracing::warn!(error = %e, "links_load_failed");
                Vec::new()
            })
        });
        let mut chats: HashMap<i64, VecDeque<LinkRecord>> = HashMap::new();
        for row in rows {
            chats.entry(row.chat_id).or_default().push_back(row);
        }
        BannedLinks { chats, store }
    }

    /// Number of banned destinations in all chats.
    pub fn count(&self) -> usize {
        self.chats
            .values()
            .flatten()
            .filter(|link| link.banned)
            .count()
    }

    /// The first of `links` that a ban in `chat` taught, if any.
    pub fn find<'a>(&self, chat: i64, links: &'a BTreeSet<String>) -> Option<&'a str> {
        let known = self.chats.get(&chat)?;
        links
            .iter()
            .find(|link| known.iter().any(|k| k.banned && k.link == **link))
            .map(String::as_str)
    }

    /// Remember up to [`MAX_PER_BAN`] of `links` from the profile of `user`,
    /// banned in `chat`. Known ones are left as they are, so a destination
    /// an admin cleared stays cleared. Returns how many were new.
    pub fn learn(&mut self, chat: i64, user: i64, links: &BTreeSet<String>) -> usize {
        let new: Vec<&String> = links
            .iter()
            .filter(|link| !self.is_known(chat, link))
            .take(MAX_PER_BAN)
            .collect();
        for link in &new {
            self.put(LinkRecord {
                chat_id: chat,
                user_id: user,
                link: (*link).clone(),
                banned: true,
            });
        }
        new.len()
    }

    /// An admin said `user` of `chat` is no spammer: clear for good `links`
    /// and everything learned from their profile.
    pub fn clear(&mut self, chat: i64, user: i64, links: &BTreeSet<String>) {
        let mut cleared: BTreeSet<String> = links.iter().take(MAX_PER_BAN).cloned().collect();
        cleared.extend(self.learned_from(chat, user));
        for link in cleared {
            self.remove(chat, &link);
            self.put(LinkRecord {
                chat_id: chat,
                user_id: user,
                link,
                banned: false,
            });
        }
    }

    /// The ban of `user` in `chat` was undone: forget what it taught.
    pub fn forget(&mut self, chat: i64, user: i64) {
        for link in self.learned_from(chat, user) {
            self.remove(chat, &link);
        }
    }

    fn is_known(&self, chat: i64, link: &str) -> bool {
        self.chats
            .get(&chat)
            .is_some_and(|known| known.iter().any(|k| k.link == link))
    }

    fn learned_from(&self, chat: i64, user: i64) -> Vec<String> {
        self.chats.get(&chat).map_or_else(Vec::new, |known| {
            known
                .iter()
                .filter(|k| k.banned && k.user_id == user)
                .map(|k| k.link.clone())
                .collect()
        })
    }

    /// Add `record` as the newest, then drop the chat's oldest over the limit.
    fn put(&mut self, record: LinkRecord) {
        if let Some(store) = &self.store {
            if let Err(e) = store.add_link(&record) {
                tracing::warn!(error = %e, "link_save_failed");
            }
        }
        let chat = record.chat_id;
        let known = self.chats.entry(chat).or_default();
        known.push_back(record);
        if known.len() > MAX_PER_CHAT {
            if let Some(oldest) = known.front().map(|k| k.link.clone()) {
                self.remove(chat, &oldest);
            }
        }
    }

    fn remove(&mut self, chat: i64, link: &str) {
        if let Some(known) = self.chats.get_mut(&chat) {
            known.retain(|k| k.link != link);
        }
        if let Some(store) = &self.store {
            if let Err(e) = store.remove_link(chat, link) {
                tracing::warn!(error = %e, "link_delete_failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: i64 = -1;
    const SPAMMER: i64 = 7;

    fn set(links: &[&str]) -> BTreeSet<String> {
        links.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn a_ban_teaches_its_own_chat_only() {
        let mut links = BannedLinks::new(None);

        links.learn(CHAT, SPAMMER, &set(&["@shop", "shop.example/1"]));

        assert_eq!(links.find(CHAT, &set(&["@shop", "@zoo"])), Some("@shop"));
        assert_eq!(links.find(CHAT, &set(&["shop.example/2"])), None);
        assert_eq!(links.find(-2, &set(&["@shop"])), None);
    }

    #[test]
    fn a_cleared_destination_is_never_learned_again() {
        // Arrange
        let mut links = BannedLinks::new(None);
        links.learn(CHAT, SPAMMER, &set(&["@community", "@shop"]));

        // Act: another member with the same channel was reported and pardoned.
        links.clear(CHAT, 8, &set(&["@community"]));
        let learned = links.learn(CHAT, 9, &set(&["@community"]));

        // Assert
        assert_eq!(learned, 0);
        assert_eq!(links.find(CHAT, &set(&["@community"])), None);
        assert_eq!(links.find(CHAT, &set(&["@shop"])), Some("@shop"));
    }

    #[test]
    fn a_pardon_clears_what_the_ban_taught() {
        let mut links = BannedLinks::new(None);
        links.learn(CHAT, SPAMMER, &set(&["@blog"]));

        links.clear(CHAT, SPAMMER, &BTreeSet::new());

        assert_eq!(links.find(CHAT, &set(&["@blog"])), None);
        assert_eq!(links.count(), 0);
    }

    #[test]
    fn an_undone_ban_is_forgotten_but_can_be_taught_again() {
        let mut links = BannedLinks::new(None);
        links.learn(CHAT, SPAMMER, &set(&["@blog"]));
        links.learn(CHAT, 8, &set(&["@shop"]));

        links.forget(CHAT, SPAMMER);

        assert_eq!(links.find(CHAT, &set(&["@blog"])), None);
        assert_eq!(links.find(CHAT, &set(&["@shop"])), Some("@shop"));
        assert_eq!(links.learn(CHAT, SPAMMER, &set(&["@blog"])), 1);
    }

    #[test]
    fn lessons_survive_a_restart() {
        // Arrange
        let store = Store::in_memory().unwrap();
        let mut before = BannedLinks::new(Some(store.clone()));
        before.learn(CHAT, SPAMMER, &set(&["@blog", "@shop", "@zoo"]));
        before.clear(CHAT, 8, &set(&["@blog"]));
        before.learn(CHAT, 9, &set(&["@gone"]));
        before.forget(CHAT, 9);

        // Act
        let mut after = BannedLinks::new(Some(store));

        // Assert
        assert_eq!(after.count(), 2);
        assert_eq!(after.find(CHAT, &set(&["@blog", "@gone"])), None);
        assert_eq!(after.find(CHAT, &set(&["@shop"])), Some("@shop"));
        assert_eq!(after.learn(CHAT, 10, &set(&["@blog"])), 0, "stays cleared");
    }

    #[test]
    fn memory_is_bounded() {
        // Arrange
        let store = Store::in_memory().unwrap();
        let mut links = BannedLinks::new(Some(store.clone()));
        let many: BTreeSet<String> = (0..50).map(|i| format!("@many{i}")).collect();

        // Act
        let from_one_ban = links.learn(CHAT, SPAMMER, &many);
        for i in 0..MAX_PER_CHAT as i64 {
            links.learn(CHAT, i, &set(&[&format!("@shop{i}")]));
        }

        // Assert
        assert_eq!(from_one_ban, MAX_PER_BAN);
        assert_eq!(links.count(), MAX_PER_CHAT);
        assert_eq!(store.links().unwrap().len(), MAX_PER_CHAT);
        assert_eq!(links.find(CHAT, &many), None, "the oldest went first");
    }
}
