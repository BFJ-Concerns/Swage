// What every test starts from.
import { afterEach } from "vitest";

import { forgetDraftsForTest } from "./lib/stores/drafts";

// A draft outlives the composer it was written in, as it does on the page,
// so one test's would otherwise be the next test's.
afterEach(forgetDraftsForTest);
