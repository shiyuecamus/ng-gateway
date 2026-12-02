import assert from 'node:assert/strict';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import Ajv2020 from 'ajv/dist/2020.js';
import { compile } from 'json-schema-to-typescript';

const [schemaDir, outputDir] = process.argv.slice(2);
assert.ok(schemaDir && outputDir, 'Schema and output directories are required');
await mkdir(outputDir);

const json = async (path) => JSON.parse(await readFile(path, 'utf8'));
const request = await json('request.json');
const forged = await json('forged.json');
const response = await json(join(schemaDir, 'response.json'));

const maxRevision = 18_446_744_073_709_551_615n;
const validator = new Ajv2020({ strict: true, allErrors: true });
validator.addFormat('gateway-uint64-decimal', {
  type: 'string',
  validate: (text) => /^(0|[1-9][0-9]{0,19})$/.test(text) && BigInt(text) <= maxRevision,
});

const input = await json(join(schemaDir, 'input.schema.json'));
const output = await json(join(schemaDir, 'output.schema.json'));
assert.equal(input.$schema, 'https://json-schema.org/draft/2020-12/schema');
assert.equal(output.$schema, input.$schema);
assert.ok(input.$defs && output.$defs, 'The nested generic root must preserve references');
const validateInput = validator.compile(input);
const validateOutput = validator.compile(output);
assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
assert.equal(validateInput(forged), false);
assert.ok(validateInput.errors.some((error) => error.keyword === 'additionalProperties' &&
  error.params.additionalProperty === 'committed'), JSON.stringify(validateInput.errors));
assert.equal(validateInput(response), false);
assert.equal(validateOutput(request), false);
for (const value of [18446744073709551615, '18446744073709551616', '01', '+1', null]) {
  assert.equal(validateInput({ data: { ...request.data, expected_revision: value } }), false);
}
assert.ok(validateInput({ data: { ...request.data, expected_revision: '0' } }));
assert.ok(validateInput({ data: { ...request.data, expected_revision: '9007199254740993' } }));

for (const [shape, name, file] of [
  [input, 'ChangeRequest', 'input.d.ts'],
  [output, 'ChangeResponse', 'output.d.ts'],
]) {
  const declaration = await compile({ ...shape, title: name }, name, {
    bannerComment: '// Generated from the locked Rust wire fixture.',
    unknownAny: true,
    strictIndexSignatures: true,
    unreachableDefinitions: false,
  });
  await writeFile(join(outputDir, file), declaration, { flag: 'wx' });
}
