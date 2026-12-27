# 13. Storefront profiles and learning from bans

- Status: accepted
- Date: 2026-12-27
- Extends: [ADR 0009](0009-admin-feedback-loop.md)

## Context

Resellers join groups and never write. Their profile is the ad: the bio or
the channel shown in it links to a shop, and the "joined" notice puts the
account in front of everyone. The profile rule of v0.4.0 let them through on
purpose, because it allows ordinary links in a bio.

We considered other gates and rejected them:

- **A captcha or a question on joining.** These are live or AI-driven
  accounts that pass either, while real newcomers drop off.
- **Join requests.** They need the bot to be up for anyone to get in.
- **Re-reading newcomers' profiles for some days.** Throwaway accounts are
  short-lived and rarely change their bio.

What such an account cannot hide is the thing it advertises.

## Decision

- **Storefront rule (`heuristics::is_storefront`).** A bio or a channel
  description is an ad when it names a known card-shop platform, or has a
  link next to at least three letters of a script listed in
  `ANTISPAM_PROFILE_AD_SCRIPTS` (default `chinese`; the bot is made for
  Russian and English chats). A script or a link alone is not enough.
- **Links from bans (`banned_links.rs`).** When a member is banned, the bot
  reads their profile and stores where it sends people, per chat. A newcomer
  whose name, bio or channel has one of these destinations is treated like
  any profile ad.
- **One hook.** Lessons come from the `chat_member` update that reports the
  ban, so bans by the bot, by `/spam`, from a report and by hand in Telegram
  all count. Muting teaches nothing.
- **Exact pages (`links.rs`).** A site is remembered with its path, since
  many shops share a host; all spellings of a Telegram account share one key.
- **What is never learned:**
  - sites where everyone has a page, and Telegram's own accounts;
  - the group, its linked channel, its admins and the bot, so that a spammer
    cannot turn the bot against the group by naming them;
  - profiles of trusted members, and of members banned with `/ban` or for
    warnings: they were banned for behaviour, and their channel may be one
    other members know too.
- **Undoing.** "Not spam" marks the links in the report, and those learned
  from that member, as cleared: they are not learned again. Unbanning by hand
  only forgets what that ban taught.
- **Limits.** 10 links per ban, 120 characters per link, 1,000 links per
  chat, oldest dropped first.
- **Storage.** Migration 5 adds the table `profile_links`. Older versions
  ignore it, so going back to 0.4.x needs no restore.

## Consequences

- One ban by an admin stops the following accounts of the same seller
  without any further work.
- Joining costs up to two `getChat` calls, and a ban up to two more.
- A spammer can plant someone else's channel in their bio before being
  banned. Newcomers who link that channel are then banned until an admin
  presses "Not spam" once. Trusted members are not affected.
- A chat whose members write Chinese must change
  `ANTISPAM_PROFILE_AD_SCRIPTS`.
