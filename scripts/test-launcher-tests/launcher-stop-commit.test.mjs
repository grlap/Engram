import { initLauncherTestSupport } from "./setup.mjs";
import { registerStopTests } from "./stop.mjs";
import { registerPosixStopTests } from "./posix-stop.mjs";
import { registerCommitInputTests } from "./commit-input.mjs";

const support = initLauncherTestSupport();
registerStopTests(support);
registerPosixStopTests(support);
registerCommitInputTests(support);
