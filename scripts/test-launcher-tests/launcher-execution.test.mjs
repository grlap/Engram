import { initLauncherTestSupport } from "./setup.mjs";
import { registerExecutionFixtures, registerExecutionAdmission, registerExecutionEnvironment } from "./execution.mjs";
import { registerLifecycleTests } from "./lifecycle.mjs";

const support = initLauncherTestSupport();
registerExecutionFixtures(support);
registerLifecycleTests(support);
registerExecutionAdmission(support);
registerExecutionEnvironment(support);
