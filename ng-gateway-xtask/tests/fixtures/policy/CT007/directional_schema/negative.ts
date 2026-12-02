import type { ChangeRequest } from './types/input.js';
import type { ChangeResponse } from './types/output.js';

export const extraOutputField: ChangeRequest = {
  data: { expected_revision: '1', reason: 'maintenance', committed: true },
};
export const numericRevision: ChangeRequest = {
  data: { expected_revision: 9007199254740993, reason: 'maintenance' },
};
export const oldSpelling: ChangeRequest = {
  data: { expectedRevision: '1', reason: 'maintenance' },
};
export const leakedRequestField: ChangeResponse = {
  data: { expected_revision: '1', committed: true, reason: 'maintenance' },
};
