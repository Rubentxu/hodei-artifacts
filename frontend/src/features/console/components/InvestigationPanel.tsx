/**
 * Contextual read-only investigation of an artefact.
 *
 * The panel queries `POST /api/v1/investigations` using the canonical HRN
 * provided by the service authority (`PackageView.capsule.subject`) and an
 * optional bounded question. It presents the report without mixing finding
 * classes, without hiding verification status or basis, and without claiming
 * exhaustiveness when coverage is partial. When the deployment has no active
 * investigator or model, it reports the limit honestly and never simulates
 * results.
 */

import { useEffect, useState, type FormEvent } from 'react';
import { RefreshCw, Search } from 'lucide-react';

import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/Card';
import { Input } from '@/components/ui/Input';

import { useAuthStore } from '@/shared/stores/auth.store';
import { resolveCitation } from '../api/consoleApi';
import { failureOf } from '../api/errors';
import type {
  CitationRequest,
  CitationView,
  FreshnessResponse,
  InvestigationCoverage,
  InvestigationFindingKind,
  InvestigationFreshnessStatus,
  InvestigationVerificationStatus,
} from '../api/types';
import { useInvestigate, useInvestigateFreshness } from '../hooks/useConsole';
import { FailureNotice } from './FailureNotice';

/** Maximum question length accepted by the investigation contract. */
const MAX_QUESTION_LENGTH = 2000;

/** Distinct human-readable labels for each finding class. */
const FINDING_KIND_LABELS: Record<InvestigationFindingKind, string> = {
  verified_fact: 'Verified fact',
  evidence_backed_claim: 'Evidence-backed claim',
  inference: 'Inference',
  uncertainty: 'Uncertainty',
  recommendation: 'Recommendation',
};

/** Distinct badge variants for each finding class. */
const FINDING_KIND_VARIANTS: Record<
  InvestigationFindingKind,
  'success' | 'info' | 'secondary' | 'warning' | 'default'
> = {
  verified_fact: 'success',
  evidence_backed_claim: 'info',
  inference: 'secondary',
  uncertainty: 'warning',
  recommendation: 'default',
};

/** Labels for each deterministic verification status. */
const STATUS_LABELS: Record<InvestigationVerificationStatus, string> = {
  verified: 'Verified',
  unverified: 'Unverified',
  contradicted: 'Contradicted',
  unverifiable: 'Unverifiable',
};

/** Badge variants for each deterministic verification status. */
const STATUS_VARIANTS: Record<
  InvestigationVerificationStatus,
  'success' | 'warning' | 'danger' | 'secondary'
> = {
  verified: 'success',
  unverified: 'warning',
  contradicted: 'danger',
  unverifiable: 'secondary',
};

const isPartialCoverage = (
  coverage: InvestigationCoverage
): coverage is { partial: { omitted: number } } =>
  typeof coverage === 'object' && coverage !== null && 'partial' in coverage;

const FRESHNESS_LABELS: Record<InvestigationFreshnessStatus, string> = {
  current: 'Freshness: Current',
  stale: 'Freshness: Stale',
  unknown: 'Freshness: Unknown',
};

const FRESHNESS_VARIANTS: Record<
  InvestigationFreshnessStatus,
  'success' | 'danger' | 'warning'
> = {
  current: 'success',
  stale: 'danger',
  unknown: 'warning',
};

const FreshnessDetails = ({
  freshness,
  failure,
}: {
  freshness: FreshnessResponse | undefined;
  failure: ReturnType<typeof failureOf> | null;
}) => {
  if (failure !== null) {
    return (
      <div className="flex flex-col gap-2">
        <FailureNotice failure={failure} />
        <p className="text-xs text-gray-600">
          Freshness check failed; the existing investigation report is preserved
          above, and its freshness remains unverified.
        </p>
      </div>
    );
  }

  if (!freshness) {
    return (
      <p className="text-xs text-gray-600">
        Freshness has not been verified yet. Run an on-demand check to compare
        the recorded read-set against current sources.
      </p>
    );
  }

  if (freshness.status === 'current') {
    return (
      <p role="status" className="text-xs text-green-800">
        Current: the recorded read-set still matches the current sources.
      </p>
    );
  }

  if (freshness.status === 'stale') {
    const changed = freshness.changed ?? [];
    return (
      <div
        role="status"
        className="flex flex-col gap-2 rounded-md border border-red-200 bg-red-50 px-3 py-2 text-xs text-red-900"
      >
        <p className="font-medium">
          Stale: the world moved under one or more references in this report.
        </p>
        {changed.length > 0 && (
          <ul className="flex flex-col gap-1">
            {changed.map((ref, index) => (
              <li
                key={`${ref.source}-${ref.resource}-${index}`}
                className="font-mono"
              >
                [{ref.what}] {ref.kind} {ref.resource} (source: {ref.source},
                evidence: {ref.evidence})
              </li>
            ))}
          </ul>
        )}
      </div>
    );
  }

  return (
    <div
      role="status"
      className="rounded-md border border-yellow-200 bg-yellow-50 px-3 py-2 text-xs text-yellow-900"
    >
      <span className="font-medium">Unknown (not verified as current): </span>
      <span>
        {freshness.reason ??
          'A source could not be consulted; an unverified source is not current.'}
      </span>
    </div>
  );
};

export interface InvestigationPanelProps {
  /** Canonical HRN of the artefact from the backend authority. */
  subject: string;
}

/** Honest copy for each citation support state; none confirms a simulated action. */
const SUPPORT_COPY: Record<CitationView['support_state'], string> = {
  live: 'Live: this evidence currently supports at least one asserted relationship visible under this subject.',
  withdrawn_only:
    'Historical only: no live relationship supported by this evidence was found under this subject over endpoints you may read. Earlier support, if any, is not current.',
  unknown:
    'Unknown: current relationship support could not be established. This document does not establish that it still supports the conclusion.',
};

/** The viewer is remounted for each request and session, discarding late answers. */
const CitationViewer = ({ request, close }: {
  request: CitationRequest;
  close: () => void;
}) => {
  const [view, setView] = useState<CitationView | null>(null);
  const [error, setError] = useState<unknown>(null);
  useEffect(() => {
    setView(null);
    setError(null);
    const controller = new AbortController();
    let active = true;
    resolveCitation(request, controller.signal).then(
      answer => { if (active) setView(answer); },
      failure => { if (active) setError(failure); }
    );
    return () => { active = false; controller.abort(); };
  }, [request]);

  return (
    <section aria-label="Citation evidence" aria-busy={!view && !error}
      className="flex flex-col gap-3 rounded-md border border-gray-300 p-4">
      <h3 className="font-medium">Citation evidence</h3>
      <Button type="button" variant="outline" size="sm" onClick={close}>Close citation</Button>
      {!view && !error && <p role="status">Loading authorized evidence…</p>}
      {error !== null && <div role="alert">
        <FailureNotice failure={failureOf(error)} />
        <p>Evidence is unavailable or access was not granted. No foreign evidence is disclosed. If the revision changed, investigate again.</p>
      </div>}
      {view && <>
        <p className="break-all font-mono">{view.evidence_id}</p>
        <p role="status">Content: {view.content_state}</p>
        {typeof view.text === 'string' && <pre className="whitespace-pre-wrap break-words text-sm">{view.text}</pre>}
        <h4 className="font-medium">Provenance</h4>
        {view.provenance ? <dl className="break-all text-xs">
          <dt>Evidence type</dt><dd>{view.provenance.evidence_type}</dd>
          <dt>Producer</dt><dd>{view.provenance.producer_kind}: {view.provenance.producer_id}</dd>
          <dt>Producer software version (not feed revision)</dt><dd>{view.provenance.producer_version ?? 'Unknown'}</dd>
          <dt>Content digest</dt><dd>{view.provenance.digest}</dd>
          <dt>Observed</dt><dd>{view.provenance.observed_at}</dd>
          <dt>Recorded</dt><dd>{view.provenance.recorded_at}</dd>
          <dt>Verification</dt><dd>{view.provenance.verification}</dd>
          <dt>External reference</dt><dd>{view.provenance.external_id ?? 'Unknown'}</dd>
          <dt>Source URI (not an authorized navigation link)</dt><dd>{view.provenance.uri ?? 'Unknown'}</dd>
        </dl> : <p>No evidence document is available. Relations do not establish document support.</p>}
        <h4 className="font-medium">Current relationship support: {view.support_state}</h4>
        <p>{SUPPORT_COPY[view.support_state]}</p>
        <h4 className="font-medium">Source and projection state (separate from read-set freshness)</h4>
        <dl className="text-xs">
          <dt>Feed revision</dt><dd>{view.sources.feed_revision ?? 'Unknown'}</dd>
          <dt>Collector revision</dt><dd>{view.sources.collector_revision ?? 'Unknown'}</dd>
          <dt>Observed projection cursor</dt><dd>{view.sources.projection_cursor ?? 'Unknown'}</dd>
          <dt>Projection lag</dt><dd>{view.sources.projection_lag ?? 'Unknown'}</dd>
        </dl>
        <ul className="text-xs">{view.limits.map(limit => <li key={limit}>{limit}</li>)}</ul>
      </>}
    </section>
  );
};

export const InvestigationPanel = ({ subject }: InvestigationPanelProps) => {
  const sessionEpoch = useAuthStore(state => state.sessionEpoch);
  return <ScopedInvestigationPanel key={`${sessionEpoch}:${subject}`} subject={subject} />;
};

const ScopedInvestigationPanel = ({ subject }: InvestigationPanelProps) => {
  const [citation, setCitation] = useState<CitationRequest | null>(null);
  const [question, setQuestion] = useState('');
  const investigation = useInvestigate();
  const freshness = useInvestigateFreshness();

  const trimmedSubject = subject.trim();
  const trimmedQuestion = question.trim();
  const questionTooLong = question.length > MAX_QUESTION_LENGTH;
  const canInvestigate =
    trimmedSubject.length > 0 && !questionTooLong && !investigation.isPending;

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (!canInvestigate) return;
    freshness.reset();
    setCitation(null);
    try {
      await investigation.mutateAsync(
        trimmedQuestion.length > 0
          ? { subject: trimmedSubject, question: trimmedQuestion }
          : { subject: trimmedSubject }
      );
    } catch {
      // Failure state is rendered from `investigation.error`.
    }
  };

  const failure = investigation.error ? failureOf(investigation.error) : null;
  const report = investigation.data;
  const freshnessFailure = freshness.error ? failureOf(freshness.error) : null;
  const freshnessResult = freshness.data;

  const handleCheckFreshness = async () => {
    if (!report || freshness.isPending) return;
    try {
      await freshness.mutateAsync({
        subject: report.subject,
        read_set: report.read_set,
      });
    } catch {
      // Failure state is rendered from `freshness.error` while keeping `report`.
    }
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>Investigation</CardTitle>
      </CardHeader>
      <CardContent className="flex flex-col gap-4">
        <p className="text-sm text-gray-600">
          Read-only query over recorded evidence and relations for this
          artefact. Investigation does not promote content or alter trust
          decisions.
        </p>

        <div className="rounded-md bg-gray-50 px-3 py-2 text-xs text-gray-700">
          <span className="font-medium text-gray-500">Subject HRN: </span>
          <span className="break-all font-mono">
            {trimmedSubject || 'Unavailable'}
          </span>
        </div>

        <form onSubmit={handleSubmit} className="flex flex-col gap-3">
          <Input
            label="Question (optional)"
            value={question}
            maxLength={MAX_QUESTION_LENGTH}
            onChange={event => setQuestion(event.target.value)}
            placeholder="Why is this artefact quarantined, or what evidence supports it?"
            helperText={`${question.length}/${MAX_QUESTION_LENGTH} characters. Optional; without a model, the question remains unanswered.`}
          />
          <div className="flex items-center gap-3">
            <Button
              type="submit"
              variant="outline"
              disabled={!canInvestigate}
              isLoading={investigation.isPending}
              leftIcon={<Search />}
            >
              Investigate
            </Button>
          </div>
        </form>

        {failure !== null && (
          <div className="flex flex-col gap-2">
            <FailureNotice failure={failure} />
            {(failure.kind === 'unavailable' || failure.kind === 'absence') && (
              <p className="text-sm text-gray-600">
                Investigation is not available on this deployment (the
                investigator or model is disabled, or the subject could not be
                reached). No results were simulated.
              </p>
            )}
          </div>
        )}

        {report && (
          <div className="flex flex-col gap-4 border-t border-gray-200 pt-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2">
                {isPartialCoverage(report.coverage) ? (
                  <Badge variant="warning">
                    Partial coverage ({report.coverage.partial.omitted} omitted)
                  </Badge>
                ) : (
                  <Badge variant="success">Complete coverage</Badge>
                )}
                {freshnessResult ? (
                  <Badge variant={FRESHNESS_VARIANTS[freshnessResult.status]}>
                    {FRESHNESS_LABELS[freshnessResult.status]}
                  </Badge>
                ) : (
                  <Badge variant="secondary">Freshness: Unchecked</Badge>
                )}
                <span className="text-xs text-gray-500">
                  Schema v{report.schema_version} ·{' '}
                  {report.read_set.stamps.length} read stamp(s) ·{' '}
                  {report.read_set.generations.length} source generation(s)
                </span>
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={freshness.isPending}
                isLoading={freshness.isPending}
                leftIcon={<RefreshCw />}
                onClick={handleCheckFreshness}
              >
                Check freshness
              </Button>
            </div>

            <FreshnessDetails
              freshness={freshnessResult}
              failure={freshnessFailure}
            />

            {isPartialCoverage(report.coverage) && (
              <div
                role="status"
                className="rounded-md border border-yellow-200 bg-yellow-50 px-3 py-2 text-sm text-yellow-800"
              >
                Partial coverage: {report.coverage.partial.omitted} fact(s) were
                omitted by the deployment budget. This report is not exhaustive.
              </div>
            )}

            {report.findings.length === 0 ? (
              <p className="text-sm text-gray-600">
                No findings were returned for this artefact.
              </p>
            ) : (
              <ul className="flex flex-col gap-3">
                {report.findings.map((finding, index) => (
                  <li
                    key={`${finding.kind}-${index}`}
                    className="flex flex-col gap-2 rounded-md border border-gray-200 p-3"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <Badge variant={FINDING_KIND_VARIANTS[finding.kind]}>
                        {FINDING_KIND_LABELS[finding.kind]}
                      </Badge>
                      <Badge variant={STATUS_VARIANTS[finding.status]}>
                        {STATUS_LABELS[finding.status]}
                      </Badge>
                    </div>
                    <p className="text-sm text-gray-900">{finding.statement}</p>
                    <p className="text-xs text-gray-600">
                      <span className="font-medium">Basis:</span>{' '}
                      {finding.basis}
                    </p>
                    <div className="text-xs text-gray-600">
                      <span className="font-medium">Citations: </span>
                      {finding.citations.length === 0 ? (
                        <span>none</span>
                      ) : (
                        <span className="inline-flex flex-wrap gap-2">
                          {finding.citations.map(id => <Button key={id} type="button" size="sm" variant="outline"
                            onClick={() => setCitation({
                              subject: report.subject,
                              evidence_id: id,
                              observed_digest: report.read_set.stamps.find(stamp =>
                                stamp.kind === 'evidence' && stamp.resource === id)?.verified_by,
                              observed_graph_cursor: report.read_set.generations.find(([source]) => source === 'graph')?.[1],
                            })}>
                            Open evidence {id}
                          </Button>)}
                        </span>
                      )}
                    </div>
                  </li>
                ))}
              </ul>
            )}
            {citation && <CitationViewer key={`${citation.subject}:${citation.evidence_id}`} request={citation} close={() => setCitation(null)} />}
          </div>
        )}
      </CardContent>
    </Card>
  );
};
