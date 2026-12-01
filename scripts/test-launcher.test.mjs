import { initLauncherTestSupport } from "./test-launcher-tests/setup.mjs";
import { registerRegistrationTests } from "./test-launcher-tests/registration.mjs";
import { registerOwnRunWaitTests } from "./test-launcher-tests/own-run-wait.mjs";
import { registerExecutionFixtures, registerExecutionAdmission, registerExecutionEnvironment } from "./test-launcher-tests/execution.mjs";
import { registerLifecycleTests } from "./test-launcher-tests/lifecycle.mjs";
import { registerCompletionDiagnostics, registerCompletionReceipts } from "./test-launcher-tests/completion.mjs";
import { registerRecoveryLiveness, registerRecoveryProcesses } from "./test-launcher-tests/recovery.mjs";
import { registerCountTests } from "./test-launcher-tests/counts.mjs";
import { registerStopTests } from "./test-launcher-tests/stop.mjs";
import { registerPosixStopTests } from "./test-launcher-tests/posix-stop.mjs";
import { registerCommitInputTests } from "./test-launcher-tests/commit-input.mjs";
import { registerRequestMessageTests } from "./test-launcher-tests/request-message.mjs";

const support = initLauncherTestSupport(import.meta.url);

// Preserve the original registration order, including interleaved responsibilities.
registerRegistrationTests(support);
registerOwnRunWaitTests(support);
registerExecutionFixtures(support);
registerLifecycleTests(support);
registerCompletionDiagnostics(support);
registerExecutionAdmission(support);
registerRecoveryLiveness(support);
registerCompletionReceipts(support);
registerExecutionEnvironment(support);
registerCountTests(support);
registerRecoveryProcesses(support);
registerStopTests(support);
registerPosixStopTests(support);
registerCommitInputTests(support);
registerRequestMessageTests(support);
