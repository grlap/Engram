import { devNull } from "node:os";
import { resolve } from "node:path";
import { after } from "node:test";
import { fixtureRoot, tempSnapshot, assertTempClean } from "../test-temp.mjs";
import { createSupport } from "./support.mjs";

export function initLauncherTestSupport(entryUrl = new URL("../test-launcher.test.mjs", import.meta.url).href) {
  const tempBefore = tempSnapshot();
  after(() => assertTempClean(tempBefore));
  // Isolate fixture Git commands and launcher source probes from developer configuration.
  for (const key of Object.keys(process.env)) {
    if (key.toUpperCase().startsWith("GIT_") || key.toUpperCase().startsWith("TERMAL_")) delete process.env[key];
  }
  // Restore the fixture ceiling the scrub removed: Git in a fixture never climbs
  // out into this checkout.
  Object.assign(process.env, {
    GIT_CONFIG_GLOBAL: process.platform === "win32" ? "NUL" : devNull,
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_TERMINAL_PROMPT: "0",
    GIT_CEILING_DIRECTORIES: fixtureRoot,
    ENGRAM_TEST_DISABLE_SOURCE_DEADLINE: "1",
  });
  // Candidate conformance must use the binary built from this checkout, even
  // when the outer launcher used an installed owner to admit its own input.
  process.env.ENGRAM_SOURCE_BINARY = resolve(
    import.meta.dirname,
    "..",
    "..",
    process.env.CARGO_TARGET_DIR || "target",
    "debug",
    process.platform === "win32" ? "engram.exe" : "engram",
  );
  const env = { ...process.env, TERMAL_SESSION_ID: "fixture-owner", TERMAL_CLI: process.execPath };
  return createSupport({ env, entryUrl });
}
