import { initLauncherTestSupport } from "./setup.mjs";
import { registerCompletionDiagnostics, registerCompletionReceipts } from "./completion.mjs";
import { registerCountTests } from "./counts.mjs";

const support = initLauncherTestSupport();
registerCompletionDiagnostics(support);
registerCompletionReceipts(support);
registerCountTests(support);
