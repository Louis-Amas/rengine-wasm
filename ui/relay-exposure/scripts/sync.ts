/**
 * Copies the captured Relay trade fixture into public/ so the dev server and the
 * production build can fetch it as /trades.jsonl.
 *
 *   bun run sync
 */
import { copyFileSync, mkdirSync, statSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const appRoot = resolve(here, '..');
const repoRoot = resolve(appRoot, '..', '..');

const src = resolve(repoRoot, 'crates/integration-tests/fixtures/relay_trades_last_10m.jsonl');
const dest = resolve(appRoot, 'public/trades.jsonl');

let bytes: number;
try {
  bytes = statSync(src).size;
} catch {
  console.error(`fixture not found: ${src}`);
  process.exit(1);
}

mkdirSync(dirname(dest), { recursive: true });
copyFileSync(src, dest);
console.log(`synced ${(bytes / 1024 / 1024).toFixed(2)} MB\n  from ${src}\n  to   ${dest}`);
