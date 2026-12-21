/**
 * The capability explorer: the operational coverage matrix of the
 * deployment.
 *
 * Every cell of every format the API declares, in every modality, as
 * `GET /api/v1/capabilities` reports it. The console keeps no table of
 * its own: rows, filter options and counts are derived from the answer,
 * so a format the API adds shows up here without an edit to the
 * frontend.
 *
 * Four facts are shown apart, because they are four different facts:
 * whether the deployment serves the cell, whether the release declares
 * it at all, which deployment dependency is missing when it cannot
 * serve it, and what accredits it — declared (`native_client` /
 * `protocol_only`) and observed on this deployment's own build (the
 * `conformance` block, `verified` or `unverified` with its reason).
 *
 * The reason of every state is written inside the cell and tied to its
 * badge with `aria-describedby`, so it is readable both by eye and by
 * assistive technology.
 *
 * Actions follow what the cell admits: a served cell offers the
 * creation of a repository in that format and modality —through the
 * creation dialog the console already has, without a second creation
 * flow— and a client connection example. A cell the deployment cannot
 * serve offers nothing to click that the API would refuse: only its
 * reason, degraded and visible.
 *
 * Below the matrix, the console coverage map declares where every
 * area of the served contract lives in this console — in the console,
 * API only, or requires administration. It is a static registry
 * (`../lib/coverageMap`), so it is shown even when the capabilities
 * answer cannot be loaded: the honesty of the map must not depend on
 * that one call.
 */

import { useMemo, useState } from 'react';

import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent } from '@/components/ui/Card';
import { Spinner } from '@/components/ui/Spinner';

import { failureOf } from '../api/errors';
import type { RepositorySummary } from '../api/types';
import { useCapabilities } from '../hooks/useConsole';
import {
  ACCREDITATION_LABELS,
  ALL_FILTER_VALUE,
  CELL_STATE_LABELS,
  asRepositoryMode,
  buildCapabilityMatrix,
  countCellsByState,
  filterCapabilityCells,
  matrixFormats,
  matrixModes,
} from '../lib/capabilityMatrix';
import { hasClientRecipe } from '../clientConnect/recipes';
import type { CapabilityCell, CellState } from '../lib/capabilityMatrix';
import { ClientConnectDialog } from './ClientConnectDialog';
import { CoverageMap } from './CoverageMap';
import { FailureNotice } from './FailureNotice';
import { formatLabel } from './formatLabels';
import { RepositoryCreateDialog } from './RepositoryCreateDialog';

/** The name the connection example uses, and says it is an example. */
const EXAMPLE_REPOSITORY_NAME = 'my-repository';

/** The label of a modality, as the console names it. */
const MODE_LABELS: Record<string, string> = {
  hosted: 'Hosted',
  proxy: 'Proxy',
  group: 'Group',
};

/** The badge of a cell state. */
const STATE_VARIANT: Record<CellState, 'success' | 'warning' | 'secondary'> = {
  served: 'success',
  degraded: 'warning',
  unsupported: 'secondary',
};

/** The badge of a declared accreditation level. */
const ACCREDITATION_VARIANT: Record<
  CapabilityCell['accreditation'],
  'success' | 'info' | 'secondary' | 'default'
> = {
  native_client: 'success',
  protocol_only: 'info',
  not_supported: 'secondary',
  unknown: 'default',
};

const stateReasonId = (cell: CapabilityCell): string =>
  `capability-${cell.format}-${cell.mode}-state-reason`;

const observedReasonId = (cell: CapabilityCell): string =>
  `capability-${cell.format}-${cell.mode}-observed-reason`;

/** What a cell cannot do, said once, in the reason the API gave. */
const stateReasonOf = (cell: CapabilityCell): string | null => {
  if (cell.state === 'degraded') {
    return (
      cell.unavailableReason ??
      'the deployment does not state why this operation is unavailable'
    );
  }
  if (cell.state === 'unsupported') {
    return cell.note && cell.note.length > 0
      ? cell.note
      : 'this release does not declare this format and modality';
  }
  return null;
};

interface CellRowProps {
  cell: CapabilityCell;
  onCreate: (cell: CapabilityCell) => void;
  onConnect: (cell: CapabilityCell) => void;
}

const CellRow = ({ cell, onCreate, onConnect }: CellRowProps) => {
  const reason = stateReasonOf(cell);
  const formatLabelText = formatLabel(cell.format);
  return (
    <tr data-testid={`capability-cell-${cell.format}-${cell.mode}`}>
      <th
        scope="row"
        className="border-b border-[var(--hodei-border)] px-3 py-2 text-left align-top text-sm font-medium text-[var(--hodei-text)]"
      >
        {formatLabelText}
        {formatLabelText !== cell.format && (
          <span className="block text-xs font-normal text-[var(--hodei-text-faint)]">
            {cell.format}
          </span>
        )}
      </th>
      <td className="border-b border-[var(--hodei-border)] px-3 py-2 align-top text-sm text-[var(--hodei-text)]">
        {MODE_LABELS[cell.mode] ?? cell.mode}
        {cell.dialect.length > 0 && (
          <span className="block text-xs text-[var(--hodei-text-muted)]">
            {cell.dialect}
          </span>
        )}
      </td>
      <td className="border-b border-[var(--hodei-border)] px-3 py-2 align-top">
        <Badge
          variant={STATE_VARIANT[cell.state]}
          aria-describedby={reason ? stateReasonId(cell) : undefined}
        >
          {CELL_STATE_LABELS[cell.state]}
        </Badge>
        {reason && (
          <p
            id={stateReasonId(cell)}
            className="mt-1 max-w-xs text-xs text-[var(--hodei-text-muted)]"
          >
            {reason}
          </p>
        )}
      </td>
      <td className="border-b border-[var(--hodei-border)] px-3 py-2 align-top">
        <Badge variant={ACCREDITATION_VARIANT[cell.accreditation]}>
          {ACCREDITATION_LABELS[cell.accreditation]}
        </Badge>
      </td>
      <td className="border-b border-[var(--hodei-border)] px-3 py-2 align-top">
        <ObservedVerification cell={cell} />
      </td>
      <td className="border-b border-[var(--hodei-border)] px-3 py-2 align-top">
        {cell.state === 'served' ? (
          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => onCreate(cell)}
              aria-label={`Create a ${cell.mode} ${cell.format} repository`}
            >
              New repository
            </Button>
            {hasClientRecipe(cell.format, cell.mode, cell.dialect) ? (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => onConnect(cell)}
                aria-label={`Show a client connection example for ${cell.format} ${cell.mode}`}
              >
                Client example
              </Button>
            ) : (
              <span className="text-xs text-[var(--hodei-text-muted)]">
                No client connection example for this format
              </span>
            )}
          </div>
        ) : (
          <span className="text-xs text-[var(--hodei-text-faint)]">—</span>
        )}
      </td>
    </tr>
  );
};

/** What has been observed running on this deployment's own build. */
const ObservedVerification = ({ cell }: { cell: CapabilityCell }) => {
  const conformance = cell.conformance;
  if (!conformance) {
    if (cell.state === 'unsupported') {
      return <span className="text-xs text-[var(--hodei-text-faint)]">—</span>;
    }
    return (
      <span className="text-xs text-[var(--hodei-text-muted)]">
        No observation reported
      </span>
    );
  }
  return (
    <div className="flex flex-col gap-1">
      <Badge
        variant={conformance.verified ? 'success' : 'warning'}
        aria-describedby={
          conformance.reason ? observedReasonId(cell) : undefined
        }
      >
        {conformance.verified ? 'Verified (observed)' : 'Unverified'}
      </Badge>
      {conformance.reason && (
        <p
          id={observedReasonId(cell)}
          className="max-w-xs text-xs text-[var(--hodei-text-muted)]"
        >
          {conformance.reason}
        </p>
      )}
      {conformance.deployment_commit && (
        <p className="text-xs text-[var(--hodei-text-muted)]">
          Build <code>{conformance.deployment_commit}</code>
        </p>
      )}
      {conformance.cases.length > 0 && (
        <details className="text-xs text-[var(--hodei-text-muted)]">
          <summary className="cursor-pointer select-none">
            {conformance.cases.length} declared case
            {conformance.cases.length === 1 ? '' : 's'}
          </summary>
          <ul className="mt-1 flex list-disc flex-col gap-1 pl-4">
            {conformance.cases.map(declaredCase => (
              <li key={`${declaredCase.suite}/${declaredCase.case}`}>
                <code>{declaredCase.case}</code> via {declaredCase.client} —{' '}
                {declaredCase.status}
                {declaredCase.reason ? `: ${declaredCase.reason}` : ''}
              </li>
            ))}
          </ul>
        </details>
      )}
    </div>
  );
};

export const CapabilityExplorer = () => {
  const capabilities = useCapabilities();
  const [formatFilter, setFormatFilter] = useState(ALL_FILTER_VALUE);
  const [modeFilter, setModeFilter] = useState(ALL_FILTER_VALUE);
  const [stateFilter, setStateFilter] = useState<string>(ALL_FILTER_VALUE);
  const [creationCell, setCreationCell] = useState<CapabilityCell | null>(null);
  const [connectionCell, setConnectionCell] = useState<CapabilityCell | null>(
    null
  );

  const cells = useMemo(
    () => buildCapabilityMatrix(capabilities.data),
    [capabilities.data]
  );
  const formats = useMemo(() => matrixFormats(cells), [cells]);
  const modes = useMemo(() => matrixModes(cells), [cells]);
  const counts = useMemo(() => countCellsByState(cells), [cells]);
  const visibleCells = useMemo(
    () =>
      filterCapabilityCells(cells, {
        format: formatFilter,
        mode: modeFilter,
        state: stateFilter,
      }),
    [cells, formatFilter, modeFilter, stateFilter]
  );

  if (capabilities.isLoading) {
    return (
      <section aria-label="Capability explorer" className="flex flex-col gap-4">
        <div className="flex items-center justify-center p-8" role="status">
          <Spinner />
          <span className="ml-2 text-sm text-[var(--hodei-text-muted)]">
            Loading the deployment capabilities…
          </span>
        </div>
        <CoverageMap />
      </section>
    );
  }

  if (capabilities.error) {
    return (
      <section aria-label="Capability explorer" className="flex flex-col gap-4">
        <FailureNotice
          failure={failureOf(capabilities.error)}
          headingLevel={2}
          operation="Loading the capabilities"
        />
        <CoverageMap />
      </section>
    );
  }

  const connectionRepository: RepositorySummary | null = connectionCell
    ? {
        name: EXAMPLE_REPOSITORY_NAME,
        format: connectionCell.format,
        mode: asRepositoryMode(connectionCell.mode),
        channel: 'open',
      }
    : null;

  return (
    <section
      aria-labelledby="capability-explorer-heading"
      className="flex flex-col gap-4"
    >
      <div>
        <h2
          id="capability-explorer-heading"
          className="text-lg font-semibold text-[var(--hodei-text)]"
        >
          Capability explorer
        </h2>
        <p className="mt-1 text-sm text-[var(--hodei-text-muted)]">
          The operational coverage of every format this deployment declares, as{' '}
          <code>/api/v1/capabilities</code> answers it. Served, unavailable, and
          not supported are kept apart, and so is what accredits a cell from
          what has been observed running here.
        </p>
      </div>

      <p
        className="text-sm text-[var(--hodei-text)]"
        data-testid="capability-summary"
      >
        {cells.length} cells: {counts.served} served · {counts.degraded}{' '}
        unavailable · {counts.unsupported} not supported
      </p>

      <Card padding="sm">
        <CardContent className="flex flex-wrap items-end gap-4">
          <label className="flex flex-col gap-1 text-sm font-medium">
            Format
            <select
              value={formatFilter}
              onChange={event => setFormatFilter(event.target.value)}
              aria-label="Filter by format"
              className="rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] px-3 py-2 text-sm"
            >
              <option value={ALL_FILTER_VALUE}>All formats</option>
              {formats.map(format => (
                <option key={format} value={format}>
                  {formatLabel(format)}
                </option>
              ))}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-sm font-medium">
            Modality
            <select
              value={modeFilter}
              onChange={event => setModeFilter(event.target.value)}
              aria-label="Filter by modality"
              className="rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] px-3 py-2 text-sm"
            >
              <option value={ALL_FILTER_VALUE}>All modalities</option>
              {modes.map(mode => (
                <option key={mode} value={mode}>
                  {MODE_LABELS[mode] ?? mode}
                </option>
              ))}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-sm font-medium">
            Status
            <select
              value={stateFilter}
              onChange={event => setStateFilter(event.target.value)}
              aria-label="Filter by status"
              className="rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] px-3 py-2 text-sm"
            >
              <option value={ALL_FILTER_VALUE}>All statuses</option>
              {(
                Object.entries(CELL_STATE_LABELS) as Array<[CellState, string]>
              ).map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <p
            className="ml-auto text-xs text-[var(--hodei-text-muted)]"
            role="status"
          >
            Showing {visibleCells.length} of {cells.length} cells
          </p>
        </CardContent>
      </Card>

      {visibleCells.length === 0 ? (
        <p
          className="py-6 text-center text-sm text-[var(--hodei-text-muted)]"
          role="status"
        >
          No cell matches the current filters.
        </p>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full border-collapse">
            <caption className="sr-only">
              Coverage matrix of {cells.length} format and modality cells
              reported by the deployment capabilities
            </caption>
            <thead>
              <tr>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Format
                </th>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Modality
                </th>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Status
                </th>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Accreditation
                </th>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Observed verification
                </th>
                <th
                  scope="col"
                  className="border-b border-[var(--hodei-border)] px-3 py-2 text-left text-xs font-semibold text-[var(--hodei-text)]"
                >
                  Actions
                </th>
              </tr>
            </thead>
            <tbody>
              {visibleCells.map(cell => (
                <CellRow
                  key={`${cell.format}:${cell.mode}`}
                  cell={cell}
                  onCreate={setCreationCell}
                  onConnect={setConnectionCell}
                />
              ))}
            </tbody>
          </table>
        </div>
      )}

      <CoverageMap />

      <RepositoryCreateDialog
        open={creationCell !== null}
        onClose={() => setCreationCell(null)}
        initialSelection={
          creationCell
            ? { format: creationCell.format, mode: creationCell.mode }
            : null
        }
      />
      <ClientConnectDialog
        repository={connectionRepository}
        cell={connectionCell}
        onClose={() => setConnectionCell(null)}
      />
    </section>
  );
};
