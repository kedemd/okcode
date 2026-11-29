'use strict';
// Child process for worker-lifecycle.test.js, run with OKCODE_TEST_NO_THREADS: no worker can start, so
// every call must reject (never hang). Prints the settled outcomes as JSON.
const { openWorkspace } = require('../../lib/workspace');
const { localFs } = require('../../lib/access');
(async () => {
    const out = [];
    for (let i = 0; i < 3; i++) {
        out.push(
            await openWorkspace({ id: `nt${i}`, access: localFs(__dirname) }).then(
                () => 'resolved',
                (e) => String(e.message),
            ),
        );
    }
    process.stdout.write(JSON.stringify(out) + '\n');
    process.exit(0);
})();
