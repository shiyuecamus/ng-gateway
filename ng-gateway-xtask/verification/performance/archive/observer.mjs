// Resolve the frozen application's wire vocabulary only for a reference process.
import { readFileSync } from 'node:fs';

let contract;
function protocol() {
  contract ??= JSON.parse(readFileSync(new URL('./observer-protocol.json', import.meta.url), 'utf8'));
  return contract;
}

export function referenceReader(ordinal) {
  return protocol().monitor_prefix + ordinal;
}

export function configureReference(environment) {
  const { signals } = protocol();
  for (const key of Object.keys(environment)) {
    if (!key.startsWith('NG_MEASURE_')) continue;
    const name = signals[key];
    if (!name || Object.hasOwn(environment, name)) throw new Error(`Unknown or duplicate reference signal ${key}`);
    environment[name] = environment[key];
    delete environment[key];
  }
}
