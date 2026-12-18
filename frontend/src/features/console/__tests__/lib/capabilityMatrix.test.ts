/**
 * The coverage matrix built out of the capabilities answer.
 *
 * The matrix is derived, never transcribed: these tests pin the
 * classification of the four facts that must never be confused —
 * served, degraded by a missing dependency, not supported by the
 * release, and the accreditation a cell declares against the one it
 * has observed on this deployment's own build.
 */

import { describe, expect, it } from 'vitest';

import type { paths } from '@/shared/types/api-contract.generated';

import type { ModeCapability } from '../../api/types';
import {
  ALL_FILTER_VALUE,
  ACCREDITATION_LABELS,
  CELL_STATE_LABELS,
  buildCapabilityMatrix,
  countCellsByState,
  filterCapabilityCells,
  matrixFormats,
  matrixModes,
} from '../../lib/capabilityMatrix';

type CanonicalCapabilitiesResponse =
  paths['/api/v1/capabilities']['get']['responses'][200]['content']['application/json'];

const operation = (patch: Partial<ModeCapability>): ModeCapability => ({
  mode: 'hosted',
  dialect: 'raw-http',
  declarable: true,
  served: true,
  accreditation: 'native_client',
  accredited_with_native_client: true,
  requires: [],
  ...patch,
});

const capabilitiesOf = (
  declared: Array<{ name: string; operations: ModeCapability[] }>
): CanonicalCapabilitiesResponse => ({
  formats: [],
  actions: [],
  declared_formats: declared.map(format => ({
    name: format.name,
    modes: format.operations
      .filter(operation => operation.served)
      .map(operation => operation.mode),
    operations: format.operations,
  })),
  profiles: [
    {
      name: 'mcp-descriptor-registry',
      kind: 'descriptor_registry',
      dialect: 'mcp-registry-v0.1',
      served: true,
      accreditation: 'protocol_only',
      accredited_with_native_client: false,
      requires: ['catalog_writer', 'catalog_reader', 'content_store'],
      note: 'the descriptors are published administratively under Cedar; the packages they point at are verified by digest, and the servers are never run; the group of the catalogs is a read-only view of this same dialect over the private registry and the mirror, and is not a repository format',
    },
  ],
  deployment: {
    repository_creation: { available: true },
    catalog_search: { available: true },
    proxy: { available: true },
    apt_snapshots: { available: true },
    rpm_snapshots: { available: true },
    trusted_channel: { available: true },
    promotions: { available: true },
    signed_urls: { available: true },
    trusted_publishers: { available: true },
    investigations: { available: true },
    mcp_registry: { available: true },
    mcp_mirror: { available: true },
    repository_configuration: { available: true },
    mcp_mirror_review: { available: true },
    iam_admin: { available: false },
  },
});

describe('buildCapabilityMatrix', () => {
  it('classifies served, degraded and unsupported cells without confusing them', () => {
    const cells = buildCapabilityMatrix(
      capabilitiesOf([
        {
          name: 'raw',
          operations: [
            operation({ mode: 'hosted' }),
            operation({
              mode: 'proxy',
              served: false,
              accreditation: 'protocol_only',
              accredited_with_native_client: false,
              requires: ['proxy'],
              unavailable_reason:
                'proxy plane is not configured in this deployment',
            }),
            operation({
              mode: 'group',
              declarable: false,
              served: false,
              accreditation: 'not_supported',
              accredited_with_native_client: false,
              dialect: 'unsupported',
              note: 'raw serves hosted, proxy and group in this release',
            }),
          ],
        },
      ])
    );

    expect(cells).toHaveLength(3);
    expect(cells[0].state).toBe('served');
    expect(cells[1].state).toBe('degraded');
    expect(cells[1].accreditation).toBe('protocol_only');
    expect(cells[1].unavailableReason).toBe(
      'proxy plane is not configured in this deployment'
    );
    expect(cells[2].state).toBe('unsupported');
    expect(cells[2].declarable).toBe(false);
    expect(cells[2].note).toContain('raw serves hosted');
  });

  it('carries the observed conformance block next to the declared accreditation', () => {
    const conformance = {
      deployment_commit: 'b1',
      verified: true,
      status: 'verified',
      cases: [
        {
          suite: 'hsp120_raw',
          case: 'raw_roundtrip',
          client: 'curl',
          modality: 'hosted',
          status: 'verified',
        },
      ],
    };
    const cells = buildCapabilityMatrix(
      capabilitiesOf([
        {
          name: 'raw',
          operations: [operation({ mode: 'hosted', conformance })],
        },
      ])
    );

    expect(cells[0].accreditation).toBe('native_client');
    expect(cells[0].conformance).toEqual(conformance);
    expect(cells[0].conformance?.verified).toBe(true);
  });

  it('keeps nullable wire details and classifies unrecognized accreditation as unknown', () => {
    const cells = buildCapabilityMatrix(
      capabilitiesOf([
        {
          name: 'raw',
          operations: [
            operation({
              accreditation: 'future_accreditation',
              note: null,
              unavailable_reason: null,
              conformance: null,
            }),
          ],
        },
      ])
    );

    expect(cells[0].accreditation).toBe('unknown');
    expect(cells[0].note).toBeNull();
    expect(cells[0].unavailableReason).toBeNull();
    expect(cells[0].conformance).toBeNull();
  });

  it('adds a row for a format the API newly declares, without a frontend list', () => {
    const before = buildCapabilityMatrix(
      capabilitiesOf([
        { name: 'raw', operations: [operation({ mode: 'hosted' })] },
      ])
    );
    expect(matrixFormats(before)).toEqual(['raw']);

    const after = buildCapabilityMatrix(
      capabilitiesOf([
        { name: 'raw', operations: [operation({ mode: 'hosted' })] },
        {
          name: 'swift',
          operations: [
            operation({ mode: 'hosted' }),
            operation({
              mode: 'proxy',
              declarable: false,
              served: false,
              accreditation: 'not_supported',
              dialect: 'unsupported',
            }),
          ],
        },
      ])
    );
    expect(matrixFormats(after)).toEqual(['raw', 'swift']);
    expect(after.filter(cell => cell.format === 'swift')).toHaveLength(2);
  });

  it('falls back to the classic served list when the payload has no operations', () => {
    // This local projection input is not a canonical HTTP response.
    const cells = buildCapabilityMatrix({
      formats: [
        { name: 'maven2', modes: ['hosted', 'proxy'] },
        { name: 'oci', modes: ['hosted'] },
      ],
    });

    expect(cells).toHaveLength(3);
    expect(cells.every(cell => cell.state === 'served')).toBe(true);
    expect(cells.every(cell => cell.accreditation === 'unknown')).toBe(true);
    expect(matrixModes(cells)).toEqual(['hosted', 'proxy']);
  });

  it('answers with an empty matrix when there is no answer', () => {
    expect(buildCapabilityMatrix(null)).toEqual([]);
    expect(buildCapabilityMatrix(undefined)).toEqual([]);
  });
});

describe('filterCapabilityCells', () => {
  const cells = buildCapabilityMatrix(
    capabilitiesOf([
      {
        name: 'rpm',
        operations: [
          operation({ mode: 'hosted' }),
          operation({
            mode: 'proxy',
            served: false,
            accreditation: 'protocol_only',
            accredited_with_native_client: false,
            requires: ['proxy', 'rpm_snapshots'],
            unavailable_reason:
              'rpm proxy snapshot store is not configured in this deployment',
          }),
          operation({ mode: 'group' }),
        ],
      },
      {
        name: 'hf',
        operations: [
          operation({
            mode: 'group',
            declarable: false,
            served: false,
            accreditation: 'not_supported',
            dialect: 'hf-group-unsupported',
          }),
        ],
      },
    ])
  );

  it('filters by format, modality and state, and combines them', () => {
    const everything = filterCapabilityCells(cells, {
      format: ALL_FILTER_VALUE,
      mode: ALL_FILTER_VALUE,
      state: ALL_FILTER_VALUE,
    });
    expect(everything).toHaveLength(4);

    const rpmOnly = filterCapabilityCells(cells, {
      format: 'rpm',
      mode: ALL_FILTER_VALUE,
      state: ALL_FILTER_VALUE,
    });
    expect(rpmOnly.map(cell => cell.mode)).toEqual([
      'hosted',
      'proxy',
      'group',
    ]);

    const proxyOnly = filterCapabilityCells(cells, {
      format: ALL_FILTER_VALUE,
      mode: 'proxy',
      state: ALL_FILTER_VALUE,
    });
    expect(proxyOnly.map(cell => cell.format)).toEqual(['rpm']);

    const degradedOnly = filterCapabilityCells(cells, {
      format: ALL_FILTER_VALUE,
      mode: ALL_FILTER_VALUE,
      state: 'degraded',
    });
    expect(degradedOnly.map(cell => `${cell.format}:${cell.mode}`)).toEqual([
      'rpm:proxy',
    ]);

    const unsupportedGroup = filterCapabilityCells(cells, {
      format: ALL_FILTER_VALUE,
      mode: 'group',
      state: 'unsupported',
    });
    expect(unsupportedGroup.map(cell => cell.format)).toEqual(['hf']);
  });

  it('counts each state exactly once', () => {
    expect(countCellsByState(cells)).toEqual({
      served: 2,
      degraded: 1,
      unsupported: 1,
    });
  });
});

describe('labels', () => {
  it('names the three states and every accreditation, including the legacy one', () => {
    expect(Object.keys(CELL_STATE_LABELS).sort()).toEqual(
      ['degraded', 'served', 'unsupported'].sort()
    );
    expect(Object.keys(ACCREDITATION_LABELS).sort()).toEqual(
      ['native_client', 'protocol_only', 'not_supported', 'unknown'].sort()
    );
    expect(ACCREDITATION_LABELS.native_client).toMatch(/Native client/);
    expect(ACCREDITATION_LABELS.protocol_only).toMatch(/Protocol only/);
    expect(ACCREDITATION_LABELS.not_supported).toMatch(/Not supported/);
  });
});
