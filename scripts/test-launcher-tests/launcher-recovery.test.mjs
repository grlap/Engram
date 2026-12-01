import { initLauncherTestSupport } from "./setup.mjs";
import { registerRecoveryLiveness, registerRecoveryProcesses } from "./recovery.mjs";

const support = initLauncherTestSupport();
registerRecoveryLiveness(support);
registerRecoveryProcesses(support);
