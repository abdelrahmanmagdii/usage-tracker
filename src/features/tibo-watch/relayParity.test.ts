import { expect, it } from "vitest";
import * as watcher from "../../../tools/tibo-watch/lib.mjs";
import fixtures from "./relay-fixtures.json";

// The backend reads the Bluesky relays with a Rust copy of the watcher's
// rules (src-tauri/src/reset_feed/relay.rs), checked against this file. This
// test keeps the file equal to what tools/tibo-watch/lib.mjs answers, so a
// change to the watcher fails here until both copies agree. To add a case,
// add its input line and copy the expected answers from the failure.

// lib.d.mts declares only what the app imports.
const rules = watcher as unknown as {
  isResetTweet(text: string): boolean;
  parseOccursAt(text: string, announcedAt: string): string | null;
};

it("holds the watcher's own answers", () => {
  expect({
    relays: watcher.BSKY_ACTORS.map((actor) => ({ actor, url: watcher.bskyFeedUrl(actor, 50) })),
    classify: fixtures.classify.map(({ text, announcedAt }) => ({
      text,
      announcedAt,
      reset: rules.isResetTweet(text),
      occursAt: rules.parseOccursAt(text, announcedAt),
      plans: watcher.parsePlans(text),
    })),
    feeds: fixtures.feeds.map(({ actor, body }) => ({ actor, body, items: watcher.parseBskyFeed(body, actor) })),
    keys: fixtures.keys.map(({ announcedAt }) => ({ announcedAt, key: watcher.tweetKey(announcedAt) })),
  }).toEqual(fixtures);
});
