import { initLauncherTestSupport } from "./setup.mjs";
import { registerRegistrationTests } from "./registration.mjs";
import { registerOwnRunWaitTests } from "./own-run-wait.mjs";
import { registerRequestMessageTests } from "./request-message.mjs";

const support = initLauncherTestSupport();
registerRegistrationTests(support);
registerOwnRunWaitTests(support);
registerRequestMessageTests(support);
