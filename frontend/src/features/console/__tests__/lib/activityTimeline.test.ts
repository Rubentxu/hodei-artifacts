/**
 * The activity line composition: one chronological order across the
 * reads, and the filters that narrow it.
 *
 * The falsifiable claims: audit (spine), risk, runtime and usage
 * entries interleave by their own timestamps and nothing is grouped
 * by resource; the time, text, kind and delivery filters each remove
 * exactly what they name; the artifact HRN built for a package is
 * the canonical name the per-artifact reads require.
 */

import { describe, expect, it } from 'vitest';

import type {
  ArtifactUsage,
  AuditEvent,
  PackageView,
  RiskAssessment,
  RuntimeObservations,
} from '../../api/types';
import {
  artifactHrnForPackage,
  auditEntryOf,
  filterEntries,
  mergeChronologically,
  riskEntryOf,
  runtimeEntriesOf,
  usageEntriesOf,
  type ActivityEntry,
} from '../../lib/activityTimeline';

const DIGEST = `sha256:${'a'.repeat(64)}`;

const auditEvent = (overrides: Partial<AuditEvent>): AuditEvent => ({
  event_id: 'evt-1',
  actor: 'alice',
  tenant: 'acct-alpha',
  correlation_id: 'corr-1',
  occurred_at: '2026-12-01T10:00:00Z',
  action: 'artifact.promote',
  resource: 'hrn:hodei:artifacts:eu:acme:repository/libs',
  digest: DIGEST,
  result: 'allowed',
  delivery_state: 'delivered',
  attempts: 1,
  last_error: null,
  delivered_at: '2026-12-01T10:00:05Z',
  ...overrides,
});

const risk: RiskAssessment = {
  account: 'acct-alpha',
  artifact_hrn: 'hrn:hodei:artifacts:eu:acme:artifact/libs/sha256-aaa',
  version: '1',
  generated_at: '2026-12-05T09:00:00Z',
  dependency: {
    state: 'measured',
    criticals: 2,
    reaching: 5,
    critical_known: 2,
    advisories: [],
    ledger_version: 7,
    coverage: 'complete',
    coverage_missing: [],
  },
  code_reachability: {
    state: 'unknown',
    coverage: 'unmeasured',
    coverage_missing: [],
  },
  exposure: {
    state: 'unknown',
    observed: null,
    coverage: 'unmeasured',
    coverage_missing: [],
  },
  reasons: [{ dimension: 'dependency', detail: 'Two criticals reach it' }],
};

const runtime: RuntimeObservations = {
  account: 'acct-alpha',
  artifact_hrn: risk.artifact_hrn,
  observations: [
    {
      cluster: 'prod-eu',
      container: 'app',
      deployment_hrn: 'hrn:prod:deploy:eu:acme:deployment/web',
      deployment_name: 'web',
      deployment_revision: '3',
      desired_image: 'registry.example/libs/app:latest',
      digest_provenance: 'pinned-in-spec',
      effective_digest: DIGEST,
      effective_image_id: `containerd://image${'b'.repeat(64)}`,
      evidence_id: 'ev-1',
      expired: false,
      expires_at: '2026-12-20T00:00:00Z',
      first_seen_at: '2026-11-30T08:00:00Z',
      generation: 3,
      last_seen_at: '2026-12-08T08:00:00Z',
      namespace: 'apps',
      owner: {
        app_name: null,
        instance: null,
        managed_by: null,
        helm_release: null,
        helm_namespace: null,
      },
      pod_names: ['web-abc'],
      producer: {
        kind: 'deployment-collector',
        id: 'collector-1',
        version: null,
      },
      state: 'observed',
      uid: 'uid-1',
      verification: { method: null, status: 'VERIFIED', verified_by: null },
    },
  ],
  observation_count: 1,
  inventory_scope: {
    cluster: 'prod-eu',
    namespaces: ['apps'],
    ttl_secs: 86400,
  },
  inventory_configured: true,
  coverage: 'complete',
  coverage_missing: [],
  limitations: [],
};

const WINDOW_START = Math.floor(Date.parse('2026-12-03T00:00:00Z') / 1000);

const usage: ArtifactUsage = {
  account: 'acct-alpha',
  repository: 'libs',
  digest: DIGEST,
  windows: [
    {
      authorized: 4,
      bytes_emitted: 1024,
      cache_hits: 1,
      cache_misses: 2,
      cache_mixed: 0,
      cache_unknown: 0,
      cancelled: 0,
      completed: 3,
      failed: 0,
      heads: 1,
      last_access: WINDOW_START + 60,
      ranges: 0,
      started: 3,
      window_start: WINDOW_START,
    },
  ],
  window_count: 1,
  totals: {
    authorized: 4,
    bytes_emitted: 1024,
    cache_hits: 1,
    cache_misses: 2,
    cache_mixed: 0,
    cache_unknown: 0,
    cancelled: 0,
    completed: 3,
    failed: 0,
    heads: 1,
    last_access: WINDOW_START + 60,
    ranges: 0,
    started: 3,
  },
  window_seconds: 3600,
  retention_seconds: 86400,
  coverage: 'partial: one process',
  completion: 'whole body emitted by the server',
  limitations: ['volatile: a restart forgets it'],
};

const lineOf = (): ActivityEntry[] =>
  mergeChronologically([
    auditEntryOf(auditEvent({})), // 2026-12-01
    ...runtimeEntriesOf(runtime), // 2026-12-08
    ...usageEntriesOf(usage), // 2026-12-03
    riskEntryOf(risk), // 2026-12-05
    auditEntryOf(
      auditEvent({
        event_id: 'evt-2',
        actor: 'bob',
        occurred_at: '2026-12-10T10:00:00Z',
        action: 'artifact.download',
        delivery_state: 'pending',
        delivered_at: null,
        digest: null,
      })
    ), // 2026-12-10
  ]);

describe('activity timeline composition', () => {
  it('merges every kind into one newest-first line, interleaved', () => {
    const line = lineOf();
    expect(line.map(entry => entry.kind)).toEqual([
      'audit',
      'runtime',
      'risk',
      'usage',
      'audit',
    ]);
    expect(line[0]?.title).toBe('artifact.download');
    expect(line[1]?.title).toBe('web · app');
  });

  it('filters by kind, text, time bounds and delivery state', () => {
    const line = lineOf();

    expect(
      filterEntries(line, {
        kind: 'risk',
        text: '',
        deliveryState: 'all',
      }).map(entry => entry.kind)
    ).toEqual(['risk']);

    expect(
      filterEntries(line, {
        kind: 'all',
        text: 'ALICE',
        deliveryState: 'all',
      }).map(entry => entry.title)
    ).toEqual(['artifact.promote']);

    expect(
      filterEntries(line, {
        kind: 'all',
        text: '',
        from: '2026-12-04T00:00:00Z',
        to: '2026-12-09T00:00:00Z',
        deliveryState: 'all',
      }).map(entry => entry.kind)
    ).toEqual(['runtime', 'risk']);

    expect(
      filterEntries(line, {
        kind: 'all',
        text: '',
        deliveryState: 'pending',
      }).map(entry => entry.title)
    ).toEqual(['artifact.download']);
  });

  it('states the risk dimensions without presenting unknown as measured', () => {
    const entry = riskEntryOf(risk);
    const facts = Object.fromEntries(entry.facts.map(f => [f.label, f.value]));
    expect(facts['Dependency']).toBe('measured (complete)');
    expect(facts['Code reachability']).toBe('unknown (unmeasured)');
    expect(facts['Exposure']).toBe('unknown (unmeasured)');
    expect(facts['Reachable criticals']).toBe('2');
    expect(facts['Reason (dependency)']).toBe('Two criticals reach it');
  });

  it('builds the canonical artifact HRN a package detail scopes with', () => {
    const asset = {
      repository: 'libs',
      asset_path: 'app.whl',
      digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
      capsule: {
        subject: 'hrn:hodei:artifacts:eu:acme:repository/libs',
        version: '1',
        content_hash: 'x',
        profile: {
          subject: {
            partition: 'hodei',
            service: 'artifacts',
            region: 'eu',
            account_id: 'acme',
            resource_type: 'repository',
            resource_id: 'libs',
          },
          dimensions: [],
        },
      },
    } as unknown as PackageView;

    expect(artifactHrnForPackage(asset)).toBe(
      `hrn:hodei:artifacts:eu:acme:artifact/libs/sha256-${'a'.repeat(64)}`
    );

    const withoutCapsule = {
      ...asset,
      capsule: undefined,
    } as unknown as PackageView;
    expect(artifactHrnForPackage(withoutCapsule)).toBeNull();
  });
});
