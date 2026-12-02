import type { ChangeRequest } from './types/input.js';
import type { ChangeResponse } from './types/output.js';

const request: ChangeRequest = {
  data: { expected_revision: '18446744073709551615', reason: 'maintenance' },
};
const response: ChangeResponse = {
  data: { expected_revision: '9007199254740993', committed: true },
};
const exact: string = response.data.expected_revision;

export { exact, request, response };
