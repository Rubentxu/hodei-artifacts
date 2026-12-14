/**
 * The coverage matrix of the deployment, built out of
 * `GET /api/v1/capabilities` and nothing else.
 *
 * The console keeps no table of formats and modalities of its own: a
 * table of its own is a second truth about the same thing, and a second
 * truth drifts. Every cell here is derived from the answer of the API,
 * so a format the API adds shows up here —row, filter option and
 * count— without a single edit to the frontend.
 *
 * Four facts are kept apart on purpose, because collapsing any two of
 * them is how a console starts lying:
 * - `served`: this deployment serves the cell right now;
 * - `unsupported`: the release does not declare the cell at all;
 * - `degraded`: the release declares it, but a deployment dependency is
 *   missing (`unavailable_reason` says which one);
 * - accreditation: what accredits the cell (`native_client` or
 *   `protocol_only`), and what has been **observed** running on this
 *   deployment's own build (the `conformance` block, `verified` or
 *   `unverified` with its reason).
 */

import type {
  CellConformance,
  FormatCapability,
  ModeCapability,
  RepositoryMode,
} from '../api/types';

/** Only the fields this projection consumes; legacy inputs may omit operations. */
type MatrixFormat = Pick<FormatCapability, 'name' | 'modes'> &
  Partial<Pick<FormatCapability, 'operations'>>;

/** A local projection input, not a replacement for the canonical HTTP response. */
export interface CapabilityMatrixInput {
  formats: MatrixFormat[];
  declared_formats?: MatrixFormat[];
}

/** The accreditation a cell reports; unrecognized wire values remain unknown. */
export type CellAccreditation =
  | 'native_client'
  | 'protocol_only'
  | 'not_supported'
  | 'unknown';

/**
 * The operational state of one cell. The three states are exhaustive:
 * a served cell is served, a declarable-but-unserved cell is degraded
 * by a missing dependency, and anything else the release refuses to
 * declare at all.
 */
export type CellState = 'served' | 'degraded' | 'unsupported';

/** One `(format, mode)` cell of the coverage matrix. */
export interface CapabilityCell {
  format: string;
  mode: string;
  dialect: string;
  declarable: boolean;
  served: boolean;
  accreditation: CellAccreditation;
  accreditedWithNativeClient: boolean;
  requires: string[];
  unavailableReason?: string | null;
  note?: string | null;
  conformance?: CellConformance | null;
  state: CellState;
}

/** The filters of the matrix, as the console offers them. */
export interface CapabilityCellFilters {
  format: string;
  mode: string;
  state: string;
}

export const ALL_FILTER_VALUE = 'all';

/** The label of a cell state, as the console names it. */
export const CELL_STATE_LABELS: Record<CellState, string> = {
  served: 'Served',
  degraded: 'Unavailable (deployment)',
  unsupported: 'Not supported',
};

/** The label of an accreditation level, as the console names it. */
export const ACCREDITATION_LABELS: Record<CellAccreditation, string> = {
  native_client: 'Native client accredited',
  protocol_only: 'Protocol only (no native client)',
  not_supported: 'Not supported',
  unknown: 'Not reported',
};

/**
 * The operational state of one mode capability. Served wins, then the
 * refusal of the release, and what is left is a declarable cell the
 * deployment cannot serve for a stated reason.
 */
export const cellStateOf = (operation: ModeCapability): CellState => {
  if (operation.served) {
    return 'served';
  }
  if (!operation.declarable) {
    return 'unsupported';
  }
  return 'degraded';
};

const accreditationOf = (operation: ModeCapability): CellAccreditation => {
  switch (operation.accreditation) {
    case 'native_client':
    case 'protocol_only':
    case 'not_supported':
      return operation.accreditation;
    default:
      return 'unknown';
  }
};

/**
 * The modality as the wire names it. The vocabulary of the wire is
 * `hosted`, `proxy` and `group`; this cast is the single boundary where
 * a cell's mode becomes a `RepositorySummary` mode, and a name outside
 * the vocabulary degrades honestly in display, never in behavior.
 */
export const asRepositoryMode = (mode: string): RepositoryMode =>
  mode as RepositoryMode;

const cellOf = (
  format: MatrixFormat,
  operation: ModeCapability
): CapabilityCell => ({
  format: format.name,
  mode: operation.mode,
  dialect: operation.dialect,
  declarable: operation.declarable,
  served: operation.served,
  accreditation: accreditationOf(operation),
  accreditedWithNativeClient: operation.accredited_with_native_client,
  requires: operation.requires ?? [],
  unavailableReason: operation.unavailable_reason,
  note: operation.note,
  conformance: operation.conformance,
  state: cellStateOf(operation),
});

/**
 * A cell of a legacy payload that carries no `operations`, only the
 * classic `modes` list of what is served. The list is the served truth
 * of that payload, and the cell says exactly that and no more.
 */
const legacyCellOf = (
  format: MatrixFormat,
  mode: string
): CapabilityCell => ({
  format: format.name,
  mode,
  dialect: '',
  declarable: true,
  served: true,
  accreditation: 'unknown',
  accreditedWithNativeClient: false,
  requires: [],
  state: 'served',
});

/**
 * Flattens the capabilities answer into one row per `(format, mode)`
 * cell. The complete matrix comes from `declared_formats`, which the
 * API answers for every format it declares, served or not; a payload
 * without it falls back to `formats` so the view never shows less than
 * the API said.
 */
export const buildCapabilityMatrix = (
  capabilities?: CapabilityMatrixInput | null
): CapabilityCell[] => {
  const source = capabilities?.declared_formats ?? capabilities?.formats ?? [];
  const cells: CapabilityCell[] = [];
  for (const format of source) {
    if (format.operations && format.operations.length > 0) {
      for (const operation of format.operations) {
        cells.push(cellOf(format, operation));
      }
    } else {
      for (const mode of format.modes) {
        cells.push(legacyCellOf(format, mode));
      }
    }
  }
  return cells;
};

/** The formats present in the matrix, in the order the API named them. */
export const matrixFormats = (cells: CapabilityCell[]): string[] => [
  ...new Set(cells.map(cell => cell.format)),
];

/** The modalities present in the matrix, in the order the API named them. */
export const matrixModes = (cells: CapabilityCell[]): string[] => [
  ...new Set(cells.map(cell => cell.mode)),
];

/** The cells that match every active filter; an `all` value filters nothing. */
export const filterCapabilityCells = (
  cells: CapabilityCell[],
  filters: CapabilityCellFilters
): CapabilityCell[] =>
  cells.filter(
    cell =>
      (filters.format === ALL_FILTER_VALUE || cell.format === filters.format) &&
      (filters.mode === ALL_FILTER_VALUE || cell.mode === filters.mode) &&
      (filters.state === ALL_FILTER_VALUE || cell.state === filters.state)
  );

/** How many cells sit in each state. */
export const countCellsByState = (
  cells: CapabilityCell[]
): Record<CellState, number> => {
  const counts: Record<CellState, number> = {
    served: 0,
    degraded: 0,
    unsupported: 0,
  };
  for (const cell of cells) {
    counts[cell.state] += 1;
  }
  return counts;
};
