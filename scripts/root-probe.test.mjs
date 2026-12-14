#!/usr/bin/env node

// Optional local registrar. The required nine invoke these cases from
// scripts/parity.test.mjs so the gate count stays nine.

import test, { after } from "node:test";

import { registerRootProbeTests } from "./root-probe-harness.mjs";
import { cleanupRunRoot } from "./test-temp.mjs";

after(() => cleanupRunRoot());

registerRootProbeTests(test);
