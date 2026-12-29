import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { PAGE, pageFile } from '../browser/fixture.mjs';

test('the browser fixture serves its index on Windows and POSIX', () => {
  for (const paths of [path.win32, path.posix]) {
    assert.equal(pageFile('/?test=1', paths), paths.join(PAGE, 'index.html'));
    assert.equal(pageFile('/assets/x.js', paths), paths.join(PAGE, 'assets', 'x.js'));
  }
});
