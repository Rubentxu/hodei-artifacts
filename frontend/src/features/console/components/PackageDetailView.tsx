/**
 * The detail of an asset.
 *
 * It says what the asset is: the digest that names the bytes, how many
 * bytes there are, the version it was published as, where it came from,
 * what the evidence says about it and what has been decided about it.
 *
 * The trust comes from the grant, not from the absence of findings:
 * content nobody has ever written about is quarantined, and the view
 * says so. The decision that is shown is the live one, because a revoked
 * grant is not a grant.
 *
 * The two actions that change what the service serves —the promotion and
 * the revocation— ask before they do it, and the download asks for the
 * bytes from the content surface with the credential of the person, and
 * not from a link with the credential inside it. The promotion is
 * presented governed by the preview the detail carries: when the
 * service previews that this principal may not promote, the control
 * stays visible, disabled, with its reason —the preview governs the
 * presentation and grants nothing; the dialog still decides.
 */
import { useEffect, useRef, useState } from 'react';
import { Link, useSearchParams } from 'react-router-dom';
import {
  AlertTriangle,
  Check,
  Copy,
  Download,
  Link2,
  Lock,
  ShieldCheck,
  ShieldOff,
} from 'lucide-react';

import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/Card';
import { Input } from '@/components/ui/Input';
import { Spinner } from '@/components/ui/Spinner';
import {
  APP_DOCUMENT_TITLE,
  formatDocumentTitle,
} from '@/shared/lib/documentTitle';

import { failureOf, theReasonsOf } from '../api/errors';

import { downloadAsset } from '../api/consoleApi';
import type { PackageView, TrustDimension } from '../api/types';
import { usePackage, usePromote, useRevoke } from '../hooks/useConsole';
import { artifactHrnForPackage } from '../lib/activityTimeline';
import {
  buildCanonicalReference,
  buildShareablePackageUrl,
  digestsMatch,
  encodeAssetPath,
  formatDigest,
} from '../lib/packageReference';
import { ConfirmDialog } from './ConfirmDialog';
import { FailureNotice } from './FailureNotice';
import { InvestigationPanel } from './InvestigationPanel';
import {
  PROMOTE_CONSEQUENCE,
  REVOKE_CONSEQUENCE,
  TRUST_EXPLANATIONS,
  TRUST_LABELS,
  TRUST_VARIANT,
} from './trustLabels';

type PackageTab = 'overview' | 'evidence' | 'trust' | 'relationships';

const PACKAGE_TABS: ReadonlyArray<{ id: PackageTab; label: string }> = [
  { id: 'overview', label: 'Overview' },
  { id: 'evidence', label: 'Evidence' },
  { id: 'trust', label: 'Trust' },
  { id: 'relationships', label: 'Relationships' },
];

/**
 * Only explicitly verified/satisfied dimension states may render as green.
 * Missing, unverified, indeterminate, or unknown states never appear as
 * satisfactory.
 */
const SATISFACTORY_DIMENSION_STATES = new Set([
  'verified',
  'valid',
  'satisfied',
  'pass',
  'passed',
]);

const FAILED_DIMENSION_STATES = new Set([
  'failed',
  'invalid',
  'revoked',
  'compromised',
  'rejected',
  'denied',
  'error',
]);

const NON_PASSING_WARNING_STATES = new Set([
  'missing',
  'unverified',
  'indeterminate',
  'unknown',
  'absent',
  'pending',
]);

const dimensionBadgeVariant = (
  state: string
): 'success' | 'danger' | 'warning' | 'default' => {
  const normalized = state.trim().toLowerCase();
  if (SATISFACTORY_DIMENSION_STATES.has(normalized)) return 'success';
  if (FAILED_DIMENSION_STATES.has(normalized)) return 'danger';
  if (NON_PASSING_WARNING_STATES.has(normalized)) return 'warning';
  return 'default';
};

const packageRouteOf = (
  repository: string,
  assetPath: string
): string | null => {
  const trimmedRepo = repository.trim();
  const encodedPath = encodeAssetPath(assetPath.trim());
  if (trimmedRepo.length === 0 || encodedPath.length === 0) {
    return null;
  }
  return `/console/packages/${encodeURIComponent(trimmedRepo)}/${encodedPath}`;
};

/** Render an opaque evidence item without dropping or inventing fields. */
const formatEvidenceItem = (item: unknown): string => {
  if (typeof item === 'string') return item;
  if (typeof item === 'number' || typeof item === 'boolean') {
    return String(item);
  }
  try {
    return JSON.stringify(item, null, 2);
  } catch {
    return String(item);
  }
};

/** The bytes, in the unit that reads well. */
const theSize = (bytes: number): string => {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
};

/** The moment, as the console says it. */
const theMoment = (value: string): string => {
  const moment = new Date(value);
  return Number.isNaN(moment.getTime()) ? value : moment.toISOString();
};

/** Canonical sha256 digest format accepted by `src/handlers/promotions.rs`. */
const CANONICAL_DIGEST_RE = /^sha256:[0-9a-f]{64}$/;

/** Validates non-empty bounded text without control characters. */
const isSaneText = (value: string, max: number): boolean => {
  if (value.length === 0 || value.length > max) return false;
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code < 32 || code === 127) return false;
  }
  return true;
};

type RevokeTargetKind = 'decision' | 'digest';

type TrustOutcome =
  | {
      kind: 'promoted';
      decision_id: string;
      digest: string;
      granted: string[];
      risk_version?: number;
    }
  | {
      kind: 'revoked';
      revoked: number;
      repository: string;
      target: string;
    };

export interface PackageDetailViewProps {
  repository: string;
  path: string;
  /** Optional expected digest override (defaults to `?digest=` query param). */
  expectedDigest?: string;
}

export const PackageDetailView = ({
  repository,
  path,
  expectedDigest,
}: PackageDetailViewProps) => {
  const [searchParams] = useSearchParams();
  const detail = usePackage(repository, path);
  const promote = usePromote();
  const revoke = useRevoke();
  const [activeTab, setActiveTab] = useState<PackageTab>('overview');
  const [promoting, setPromoting] = useState(false);
  const [revoking, setRevoking] = useState(false);
  const [reason, setReason] = useState('');
  const [revokeTarget, setRevokeTarget] =
    useState<RevokeTargetKind>('decision');
  const [revokeDecisionId, setRevokeDecisionId] = useState('');
  const [revokeDigest, setRevokeDigest] = useState('');
  const [lastOutcome, setLastOutcome] = useState<TrustOutcome | null>(null);
  const [promoteRefusal, setPromoteRefusal] = useState<string | null>(null);
  const [revokeRefusal, setRevokeRefusal] = useState<string | null>(null);
  const [checkingDecision, setCheckingDecision] = useState(false);
  const [downloading, setDownloading] = useState(false);
  const [downloadFailure, setDownloadFailure] = useState<unknown>(null);
  const [copiedKey, setCopiedKey] = useState<
    'digest' | 'reference' | 'link' | null
  >(null);
  const pinnedDigest = expectedDigest ?? searchParams.get('digest') ?? '';
  const promoteLock = useRef(false);
  const revokeLock = useRef(false);

  useEffect(() => {
    setPromoting(false);
    setRevoking(false);
    setReason('');
    setLastOutcome(null);
    setPromoteRefusal(null);
    setRevokeRefusal(null);
  }, [repository, path]);

  // The document title of this screen is the loaded artifact's path:
  // the router declares no name for this route, so nothing interim
  // names the screen before its data arrives. Entering (or moving
  // to) an artifact first returns the title to the bare application
  // name; the loaded path —or, when the load failed, the requested
  // path— replaces it as soon as the outcome is known.
  useEffect(() => {
    document.title = APP_DOCUMENT_TITLE;
  }, [repository, path]);

  const loadedIdentity = detail.data
    ? detail.data.asset_path.trim() || detail.data.package_name.trim()
    : '';
  useEffect(() => {
    if (detail.data) {
      document.title = formatDocumentTitle(loadedIdentity || path);
    } else if (detail.error) {
      document.title = formatDocumentTitle(path.trim() || repository);
    }
  }, [detail.data, detail.error, loadedIdentity, path, repository]);

  if (detail.isLoading) {
    return (
      <div className="flex items-center justify-center p-8" role="status">
        <Spinner />
        <span className="ml-2 text-sm text-gray-600">Loading the asset…</span>
      </div>
    );
  }

  if (detail.error) {
    return (
      <FailureNotice
        failure={failureOf(detail.error)}
        headingLevel={2}
        operation="Loading the artifact"
      />
    );
  }

  const asset = detail.data;
  if (!asset) return null;

  const digest = formatDigest(asset.digest);
  const artifactHrn = artifactHrnForPackage(asset);

  // In Raw the version is the digest itself: showing both would name
  // the same value twice. Like Blob digest below, Identity omits the
  // duplicate; a version that says something else stays visible.
  const versionIsDigest =
    asset.package_version.trim().toLowerCase() ===
      asset.digest.value.trim().toLowerCase() ||
    asset.package_version.trim().toLowerCase() === digest.toLowerCase();

  const blobDigest = formatDigest(asset.blob.digest);
  const hasDigestMismatch =
    pinnedDigest.trim().length > 0 && !digestsMatch(pinnedDigest, asset.digest);
  const canonicalReference = buildCanonicalReference(
    asset.repository,
    asset.asset_path
  );
  const shareableUrl = buildShareablePackageUrl(
    window.location.origin,
    asset.repository,
    asset.asset_path,
    digest
  );
  const trimmedReason = reason.trim();
  const trimmedDecisionId = revokeDecisionId.trim();
  const trimmedDigest = revokeDigest.trim();
  const isReasonValid = isSaneText(trimmedReason, 1024);
  const isGrantRefValid =
    revokeTarget === 'decision'
      ? isSaneText(trimmedDecisionId, 128)
      : CANONICAL_DIGEST_RE.test(trimmedDigest);
  const actionBusy = promote.isPending || revoke.isPending || detail.isFetching;
  // The promotion preview governs the presentation only, as a blocked
  // palette entry does: shown, disabled, with its reason. It grants
  // nothing; the dialog and the service still decide. A payload without
  // a preview keeps the ordinary presentation.
  const promoteUnavailable =
    asset.promote?.kind === 'unavailable' ? asset.promote : null;

  const copyText = async (
    key: 'digest' | 'reference' | 'link',
    value: string
  ) => {
    try {
      await navigator.clipboard.writeText(value);
      setCopiedKey(key);
      setTimeout(() => {
        setCopiedKey(current => (current === key ? null : current));
      }, 2000);
    } catch {
      setCopiedKey(null);
    }
  };

  const openPromoteDialog = () => {
    if (promoteUnavailable) return;
    promote.reset();
    setPromoteRefusal(null);
    setPromoting(true);
  };

  const openRevokeDialog = () => {
    revoke.reset();
    setRevokeRefusal(null);
    setReason('');
    setRevokeTarget(asset.trust.decision?.decision_id ? 'decision' : 'digest');
    setRevokeDecisionId(asset.trust.decision?.decision_id ?? '');
    setRevokeDigest(digest);
    setRevoking(true);
  };

  const download = async () => {
    if (asset.download?.kind !== 'direct') return;
    setDownloading(true);
    setDownloadFailure(null);
    try {
      const blob = await downloadAsset(asset.download);
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = asset.asset_path.split('/').pop() ?? 'asset';
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      URL.revokeObjectURL(url);
    } catch (error) {
      setDownloadFailure(error);
    } finally {
      setDownloading(false);
    }
  };

  return (
    <div className="flex flex-col gap-6" data-testid="package-detail">
      <div className="flex min-w-0 flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h2
            className="break-all text-xl font-semibold text-gray-900"
            data-testid="package-detail-name"
          >
            {asset.package_name || asset.asset_path}
          </h2>
          <p
            className="break-all text-sm text-gray-600"
            data-testid="package-detail-location"
          >
            {asset.repository} · {asset.asset_path}
          </p>
          {asset.trust.state === 'quarantined' && (
            <p className="text-sm text-gray-600">
              {TRUST_EXPLANATIONS[asset.trust.state]}
            </p>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Badge
            variant={TRUST_VARIANT[asset.trust.state]}
            data-testid="package-detail-trust-badge"
          >
            {TRUST_LABELS[asset.trust.state]}
          </Badge>
          {/* While the detail is being asked again, what is on the
              screen is what was true a moment ago, and the console says
              so instead of letting it look like the truth. */}
          {detail.isFetching && (
            <span
              className="flex items-center gap-2 text-xs text-gray-500"
              role="status"
            >
              <Spinner />
              Updating…
            </span>
          )}
          {asset.download?.kind === 'direct' ? (
            <Button
              variant="outline"
              onClick={download}
              isLoading={downloading}
              leftIcon={<Download />}
              data-testid="package-detail-download"
            >
              Download
            </Button>
          ) : (
            <span className="text-sm text-gray-600">
              {asset.download?.kind === 'unavailable'
                ? asset.download.reason
                : 'Direct download is unavailable for this asset.'}
            </span>
          )}
          {artifactHrn !== null && (
            <Link
              className="text-[var(--hodei-link)] underline"
              data-testid="package-detail-activity-link"
              to={`/console/activity?artifact_hrn=${encodeURIComponent(
                artifactHrn
              )}&repository=${encodeURIComponent(
                asset.repository
              )}&digest=${encodeURIComponent(formatDigest(asset.digest))}`}
            >
              View activity for this artifact
            </Link>
          )}
          {asset.trust.state === 'trusted' ? (
            <Button
              variant="destructive"
              onClick={openRevokeDialog}
              disabled={actionBusy}
              leftIcon={<ShieldOff />}
              data-testid="package-detail-revoke"
            >
              Revoke
            </Button>
          ) : (
            <>
              <Button
                onClick={openPromoteDialog}
                disabled={actionBusy || promoteUnavailable !== null}
                aria-describedby={
                  promoteUnavailable
                    ? 'package-detail-promote-reason'
                    : undefined
                }
                leftIcon={promoteUnavailable ? <Lock /> : <ShieldCheck />}
                data-testid="package-detail-promote"
              >
                Promote
              </Button>
              {promoteUnavailable && (
                <span
                  id="package-detail-promote-reason"
                  data-testid="package-detail-promote-reason"
                  className="text-sm text-gray-600"
                >
                  {promoteUnavailable.reason}
                </span>
              )}
            </>
          )}
        </div>
      </div>

      {lastOutcome && (
        <div
          role="status"
          className="rounded-md border border-emerald-200 bg-emerald-50 p-4 text-sm text-emerald-900"
        >
          {lastOutcome.kind === 'promoted' ? (
            <div className="flex flex-col gap-1">
              <p className="font-semibold">Promotion granted</p>
              <p>
                Decision{' '}
                <span className="font-mono">{lastOutcome.decision_id}</span> for{' '}
                <span className="font-mono">{lastOutcome.digest}</span>
                {lastOutcome.risk_version !== undefined &&
                  ` (risk version ${lastOutcome.risk_version})`}
                .
              </p>
              {lastOutcome.granted.length > 0 && (
                <p className="text-xs text-emerald-800">
                  Granted digests: {lastOutcome.granted.join(', ')}
                </p>
              )}
            </div>
          ) : (
            <div className="flex flex-col gap-1">
              <p className="font-semibold">Trust grant revoked</p>
              <p>
                Revoked {lastOutcome.revoked} grant(s) in{' '}
                <span className="font-mono">{lastOutcome.repository}</span> for{' '}
                <span className="font-mono">{lastOutcome.target}</span>.
              </p>
            </div>
          )}
        </div>
      )}

      {downloadFailure !== null && (
        <FailureNotice
          failure={failureOf(downloadFailure)}
          operation="Downloading the file"
        />
      )}

      {hasDigestMismatch && (
        <div
          role="alert"
          className="flex items-start gap-3 rounded-lg border border-amber-300 bg-amber-50 p-4 text-amber-950"
          data-testid="package-detail-digest-mismatch"
        >
          <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-amber-600" />
          <div className="flex flex-col gap-1 text-sm">
            <p className="font-semibold">
              Content changed: this path no longer matches the expected digest
            </p>
            <p className="text-amber-900">
              Repository paths are mutable. Verify the digest before trusting or
              downloading this artifact.
            </p>
            <dl className="mt-1 grid gap-1 text-xs">
              <TheFact
                label="Expected digest"
                value={pinnedDigest.trim()}
                mono
              />
              <TheFact label="Current digest" value={digest} mono />
            </dl>
          </div>
        </div>
      )}

      <Card data-testid="package-detail-identity-card">
        <CardHeader className="flex flex-row flex-wrap items-center justify-between gap-2">
          <CardTitle>Identity</CardTitle>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              onClick={() => copyText('digest', digest)}
              data-testid="package-detail-copy-digest"
              leftIcon={copiedKey === 'digest' ? <Check /> : <Copy />}
            >
              {copiedKey === 'digest' ? 'Copied digest' : 'Copy digest'}
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => copyText('reference', canonicalReference)}
              data-testid="package-detail-copy-reference"
              leftIcon={copiedKey === 'reference' ? <Check /> : <Copy />}
            >
              {copiedKey === 'reference'
                ? 'Copied reference'
                : 'Copy reference'}
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => copyText('link', shareableUrl)}
              data-testid="package-detail-copy-link"
              leftIcon={copiedKey === 'link' ? <Check /> : <Link2 />}
            >
              {copiedKey === 'link' ? 'Copied link' : 'Copy link'}
            </Button>
          </div>
        </CardHeader>
        <CardContent>
          <dl className="grid gap-3 md:grid-cols-2">
            <TheFact label="Repository" value={asset.repository} />
            <TheFact label="Path" value={asset.asset_path} mono />
            <TheFact label="Package" value={asset.package_name || '—'} />
            {!versionIsDigest && (
              <TheFact label="Version" value={asset.package_version || '—'} />
            )}
            <TheFact label="Digest" value={digest} mono />
            <TheFact label="Size" value={theSize(asset.size_bytes)} />
            <TheFact label="Updated" value={theMoment(asset.updated_at)} />
            <TheFact label="Blob scope" value={asset.blob.scope} />
            {blobDigest !== digest && (
              <TheFact label="Blob digest" value={blobDigest} mono />
            )}
          </dl>
          <p className="mt-3 text-xs text-gray-500">
            The path is mutable; the digest identifies the exact bytes.
            Shareable links pin the digest and never include credentials.
          </p>
        </CardContent>
      </Card>

      <div
        role="tablist"
        aria-label="Package detail sections"
        data-testid="package-detail-tablist"
        className="flex gap-1 overflow-x-auto border-b border-gray-200"
        onKeyDown={event => {
          const currentIndex = PACKAGE_TABS.findIndex(
            tab => tab.id === activeTab
          );
          const nextIndex =
            event.key === 'ArrowRight'
              ? (currentIndex + 1) % PACKAGE_TABS.length
              : event.key === 'ArrowLeft'
                ? (currentIndex - 1 + PACKAGE_TABS.length) % PACKAGE_TABS.length
                : event.key === 'Home'
                  ? 0
                  : event.key === 'End'
                    ? PACKAGE_TABS.length - 1
                    : -1;
          if (nextIndex >= 0) {
            event.preventDefault();
            const nextTab = PACKAGE_TABS[nextIndex];
            setActiveTab(nextTab.id);
            document.getElementById(`tab-${nextTab.id}`)?.focus();
          }
        }}
      >
        {PACKAGE_TABS.map(tab => {
          const isSelected = activeTab === tab.id;
          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              id={`tab-${tab.id}`}
              data-testid={`package-detail-tab-${tab.id}`}
              aria-selected={isSelected}
              tabIndex={isSelected ? 0 : -1}
              onClick={() => setActiveTab(tab.id)}
              className={
                isSelected
                  ? 'shrink-0 border-b-2 border-[var(--hodei-link)] px-4 py-2 text-sm font-medium text-[var(--hodei-link)]'
                  : 'shrink-0 border-b-2 border-transparent px-4 py-2 text-sm font-medium text-gray-600 hover:text-gray-900'
              }
            >
              {tab.label}
            </button>
          );
        })}
      </div>

      <div
        role="tabpanel"
        id={`panel-${activeTab}`}
        data-testid={`package-detail-panel-${activeTab}`}
        aria-labelledby={`tab-${activeTab}`}
        tabIndex={0}
        className="flex flex-col gap-6"
      >
        {activeTab === 'overview' && <OverviewTab asset={asset} />}
        {activeTab === 'evidence' && (
          <>
            <EvidenceTab asset={asset} />
            <InvestigationPanel subject={asset.capsule.subject} />
          </>
        )}
        {activeTab === 'trust' && <TrustTab asset={asset} />}
        {activeTab === 'relationships' && <RelationshipsTab asset={asset} />}
      </div>

      <ConfirmDialog
        open={promoting}
        title="Promote to the trusted channel"
        description={PROMOTE_CONSEQUENCE}
        confirmLabel="Promote"
        pending={promote.isPending}
        onClose={() => {
          if (promote.isPending) return;
          setPromoting(false);
          setPromoteRefusal(null);
          promote.reset();
        }}
        onConfirm={async () => {
          if (promote.isPending || promoteLock.current) return;
          promoteLock.current = true;
          setLastOutcome(null);
          setPromoteRefusal(null);
          try {
            const result = await promote.mutateAsync({
              repository: asset.repository,
              path: asset.asset_path,
              digest,
            });
            if (!result.promoted) {
              setPromoteRefusal('The server did not grant the promotion.');
              return;
            }
            setLastOutcome({
              kind: 'promoted',
              decision_id: result.decision_id,
              digest: result.digest,
              granted: result.granted,
              risk_version: result.risk_version,
            });
            setPromoting(false);
          } catch {
            // The failure is shown by the dialog.
          } finally {
            promoteLock.current = false;
          }
        }}
      >
        <div className="flex flex-col gap-3">
          <dl className="grid gap-2 rounded-md border border-gray-200 bg-gray-50 p-3">
            <TheFact label="Repository" value={asset.repository} mono />
            <TheFact label="Path" value={asset.asset_path} mono />
            <TheFact label="Digest" value={digest} mono />
          </dl>
          {promote.error && (
            <FailureNotice
              failure={failureOf(promote.error)}
              operation="Promoting the artifact"
            />
          )}
          {promoteRefusal && (
            <div
              role="alert"
              className="rounded-md border border-red-200 bg-red-50 p-3 text-sm text-red-700"
            >
              {promoteRefusal}
            </div>
          )}
          {theReasonsOf(promote.error).length > 0 && (
            <ul className="list-disc space-y-1 pl-5 text-sm text-red-700">
              {theReasonsOf(promote.error).map(item => (
                <li key={item}>{item}</li>
              ))}
            </ul>
          )}
        </div>
      </ConfirmDialog>

      <ConfirmDialog
        open={revoking}
        title="Revoke the concession"
        description={REVOKE_CONSEQUENCE}
        confirmLabel="Revoke"
        destructive
        pending={revoke.isPending || checkingDecision}
        disabled={!isReasonValid || !isGrantRefValid || checkingDecision}
        onClose={() => {
          if (revoke.isPending || checkingDecision) return;
          setRevoking(false);
          setReason('');
          revoke.reset();
        }}
        onConfirm={async () => {
          if (
            revoke.isPending ||
            revokeLock.current ||
            !isReasonValid ||
            !isGrantRefValid
          ) {
            return;
          }
          revokeLock.current = true;
          setLastOutcome(null);
          setRevokeRefusal(null);
          try {
            if (revokeTarget === 'decision') {
              setCheckingDecision(true);
              const latest = await detail.refetch();
              setCheckingDecision(false);
              const currentDecisionId = latest.isError
                ? undefined
                : latest.data?.trust.decision?.decision_id;
              if (
                !currentDecisionId ||
                currentDecisionId !== trimmedDecisionId
              ) {
                setRevokeRefusal(
                  'The trust decision changed. Reopen the dialog before revoking.'
                );
                return;
              }
            }
            const payload =
              revokeTarget === 'decision'
                ? {
                    repository: asset.repository,
                    decision_id: trimmedDecisionId,
                    reason: trimmedReason,
                  }
                : {
                    repository: asset.repository,
                    digest: trimmedDigest,
                    reason: trimmedReason,
                  };
            const result = await revoke.mutateAsync(payload);
            setLastOutcome({
              kind: 'revoked',
              revoked: result.revoked,
              repository: asset.repository,
              target:
                revokeTarget === 'decision' ? trimmedDecisionId : trimmedDigest,
            });
            setRevoking(false);
            setReason('');
          } catch {
            // The failure is shown by the dialog.
          } finally {
            setCheckingDecision(false);
            revokeLock.current = false;
          }
        }}
      >
        <div className="flex flex-col gap-3">
          <dl className="grid gap-2 rounded-md border border-gray-200 bg-gray-50 p-3">
            <TheFact label="Repository" value={asset.repository} mono />
            <TheFact label="Path" value={asset.asset_path} mono />
            <TheFact label="Digest" value={digest} mono />
            {asset.trust.decision && (
              <TheFact
                label="Decision ID"
                value={asset.trust.decision.decision_id}
                mono
              />
            )}
          </dl>

          <Input
            label="Reason"
            value={reason}
            onChange={event => setReason(event.target.value)}
            placeholder="The signature does not hold"
            helperText="Required. The reason is kept with the revocation."
          />
          <fieldset className="flex flex-col gap-2">
            <legend className="text-xs font-medium uppercase tracking-wide text-gray-600">
              Grant reference
            </legend>
            <div className="flex flex-wrap gap-4">
              <label className="flex items-center gap-2 text-sm text-gray-800">
                <input
                  type="radio"
                  name="revoke-target"
                  value="decision"
                  checked={revokeTarget === 'decision'}
                  onChange={() => setRevokeTarget('decision')}
                />
                By decision ID
              </label>
              <label className="flex items-center gap-2 text-sm text-gray-800">
                <input
                  type="radio"
                  name="revoke-target"
                  value="digest"
                  checked={revokeTarget === 'digest'}
                  onChange={() => setRevokeTarget('digest')}
                />
                By digest
              </label>
            </div>
          </fieldset>
          {revokeTarget === 'decision' ? (
            <Input
              label="Grant decision ID"
              value={revokeDecisionId}
              onChange={event => setRevokeDecisionId(event.target.value)}
              placeholder="decision-1"
              helperText="Required when revoking by decision."
            />
          ) : (
            <Input
              label="Grant digest"
              value={revokeDigest}
              onChange={event => setRevokeDigest(event.target.value)}
              placeholder="sha256:..."
              helperText="Canonical lowercase sha256 digest."
            />
          )}
          {revokeRefusal && (
            <div
              role="alert"
              className="rounded-md border border-amber-300 bg-amber-50 p-3 text-sm text-amber-900"
            >
              {revokeRefusal}
            </div>
          )}
          {revoke.error && (
            <FailureNotice
              failure={failureOf(revoke.error)}
              operation="Revoking the trust grant"
            />
          )}
        </div>
      </ConfirmDialog>
    </div>
  );
};

const OverviewTab = ({ asset }: { asset: PackageView }) => (
  <Card>
    <CardHeader>
      <CardTitle>Publication</CardTitle>
    </CardHeader>
    <CardContent>
      <dl className="grid gap-3 md:grid-cols-2">
        <TheFact
          label="Published"
          value={theMoment(asset.published.published_at)}
        />
        {(asset.published.package_name !== asset.package_name ||
          asset.published.package_version !== asset.package_version) && (
          <TheFact
            label="Published package"
            value={`${asset.published.package_name} ${asset.published.package_version}`}
          />
        )}
        {formatDigest(asset.published.digest) !==
          formatDigest(asset.digest) && (
          <TheFact
            label="Published digest"
            value={formatDigest(asset.published.digest)}
            mono
          />
        )}
        {asset.published.size_bytes !== asset.size_bytes && (
          <TheFact
            label="Published size"
            value={theSize(asset.published.size_bytes)}
          />
        )}
      </dl>
    </CardContent>
  </Card>
);

const EvidenceTab = ({ asset }: { asset: PackageView }) => {
  const { capsule } = asset;
  const { subject: hrn, dimensions } = capsule.profile;
  // The served contract names a dimension with its closed vocabulary or
  // with the name an unknown dimension keeps (`{ other }`); the row reads
  // one name either way, and an absent reason or evidence list reads as
  // the empty values the row already announced.
  const dimensionRows: TrustDimension[] = dimensions.map(dimension => ({
    name:
      typeof dimension.name === 'string'
        ? dimension.name
        : dimension.name.other,
    state: dimension.state,
    evidence: dimension.evidence ?? [],
    reason: dimension.reason ?? undefined,
  }));

  return (
    <>
      <Card>
        <CardHeader>
          <CardTitle>Capsule metadata</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-4">
          <p className="text-sm text-gray-600">
            Evidence reflects individual verification dimensions recorded in the
            capsule. It is distinct from distribution trust, which requires an
            explicit grant decision. Evidence items are opaque values; this API
            exposes no package route for them, so related-artifact navigation is
            available only for resolvable referrers in Relationships.
          </p>
          <dl className="grid gap-3 md:grid-cols-2">
            <TheFact label="Capsule subject" value={capsule.subject} mono />
            <TheFact label="Capsule version" value={capsule.version} />
            <TheFact label="Content hash" value={capsule.content_hash} mono />
            <TheFact
              label="Profile subject"
              value={`${hrn.partition}:${hrn.service}:${hrn.region ?? 'global'}:${hrn.account_id}:${hrn.resource_type}/${hrn.resource_id}`}
              mono
            />
            {!hrn.region && (
              <TheFact
                label="Profile region"
                value="Not exposed (global resource)"
              />
            )}
          </dl>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Evidence dimensions</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          {dimensionRows.length === 0 ? (
            <p className="text-sm text-gray-500">
              No evidence dimensions are exposed by the API for this content
              yet.
            </p>
          ) : (
            <ul className="flex flex-col divide-y divide-gray-100">
              {dimensionRows.map(dimension => (
                <DimensionRow key={dimension.name} dimension={dimension} />
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
    </>
  );
};

const DimensionRow = ({ dimension }: { dimension: TrustDimension }) => {
  const variant = dimensionBadgeVariant(dimension.state);
  const reasonText = dimension.reason?.trim();

  return (
    <li className="flex flex-col gap-2 py-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm font-medium text-gray-900">
          {dimension.name}
        </span>
        <Badge variant={variant}>{dimension.state}</Badge>
      </div>
      <div className="text-xs text-gray-600">
        <span className="font-medium text-gray-700">Reason: </span>
        {reasonText && reasonText.length > 0 ? (
          <span>{reasonText}</span>
        ) : (
          <span className="text-gray-500">Not provided by the API</span>
        )}
      </div>
      <div className="text-xs text-gray-600">
        <span className="font-medium text-gray-700">Evidence: </span>
        {dimension.evidence.length === 0 ? (
          <span className="text-gray-500">No evidence items exposed</span>
        ) : (
          <ul className="mt-1 space-y-1">
            {dimension.evidence.map((item, index) => (
              <li
                key={`${dimension.name}-evidence-${index}`}
                className="rounded bg-gray-50 p-2 font-mono text-xs text-gray-800"
              >
                <pre className="whitespace-pre-wrap break-all">
                  {formatEvidenceItem(item)}
                </pre>
              </li>
            ))}
          </ul>
        )}
      </div>
    </li>
  );
};

const TrustTab = ({ asset }: { asset: PackageView }) => {
  const { trust } = asset;

  return (
    <>
      <Card>
        <CardHeader>
          <CardTitle>Distribution trust</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-4">
          <p className="text-sm text-gray-600">
            Distribution trust governs whether this content is served on the
            trusted channel for this repository. It comes from an explicit grant
            decision, not from the absence of findings or individual evidence
            dimensions.
          </p>
          <div className="flex items-center gap-3">
            <span className="text-xs uppercase tracking-wide text-gray-500">
              Channel status
            </span>
            <Badge variant={TRUST_VARIANT[trust.state]}>
              {TRUST_LABELS[trust.state]}
            </Badge>
          </div>
          <p className="text-sm text-gray-700">
            {TRUST_EXPLANATIONS[trust.state]}
          </p>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Grant decision</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          {trust.decision == null ? (
            <p className="text-sm text-gray-500">
              No active grant decision is exposed (the content is not currently
              granted).
            </p>
          ) : (
            <dl className="grid gap-3 md:grid-cols-2">
              <TheFact
                label="Decision ID"
                value={trust.decision.decision_id}
                mono
              />
              <TheFact label="Actor" value={trust.decision.actor} mono />
              <TheFact
                label="Granted at"
                value={theMoment(trust.decision.granted_at)}
              />
            </dl>
          )}
          <p className="text-xs text-gray-500">
            Revocation history and policy evaluation traces are not exposed by
            this endpoint.
          </p>
        </CardContent>
      </Card>
    </>
  );
};

const RelationshipsTab = ({ asset }: { asset: PackageView }) => {
  const { subject, referrers } = asset.lineage;

  return (
    <>
      <Card>
        <CardHeader>
          <CardTitle>Subject</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-2">
          {subject == null ? (
            <p className="text-sm text-gray-500">
              No parent subject digest is exposed (this asset does not hang from
              another manifest).
            </p>
          ) : (
            <>
              <TheFact
                label="Subject digest"
                value={formatDigest(subject)}
                mono
              />
              <p className="text-xs text-gray-500">
                Asset path is not exposed for the subject digest; cannot resolve
                to a package route.
              </p>
            </>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Referrers</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          {referrers.length === 0 ? (
            <p className="text-sm text-gray-500">
              No referrers are exposed for this manifest.
            </p>
          ) : (
            <ul className="flex flex-col divide-y divide-gray-100">
              {referrers.map(referrer => {
                const route = packageRouteOf(
                  asset.repository,
                  referrer.asset_path
                );
                const referrerDigest = formatDigest(referrer.digest);
                const subjectDigest = formatDigest(referrer.subject);

                return (
                  <li
                    key={`${referrer.asset_path}-${referrerDigest}`}
                    className="flex flex-col gap-2 py-3"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      {route ? (
                        <Link
                          to={route}
                          className="text-sm font-medium text-[var(--hodei-link)] hover:underline"
                        >
                          {referrer.asset_path}
                        </Link>
                      ) : (
                        <span className="text-sm font-medium text-gray-800">
                          {referrer.asset_path ||
                            'Unnamed referrer (asset path not exposed)'}
                        </span>
                      )}
                      <span className="text-xs text-gray-500">
                        {theSize(referrer.size_bytes)}
                      </span>
                    </div>
                    <dl className="grid gap-2 md:grid-cols-2">
                      <TheFact label="Digest" value={referrerDigest} mono />
                      <TheFact
                        label="Subject digest"
                        value={subjectDigest}
                        mono
                      />
                    </dl>
                    {!route && (
                      <p className="text-xs text-gray-500">
                        Package route is not resolvable from the exposed
                        identity.
                      </p>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </CardContent>
      </Card>
    </>
  );
};

interface TheFactProps {
  label: string;
  value: string;
  mono?: boolean;
}

const TheFact = ({ label, value, mono = false }: TheFactProps) => (
  <div>
    <dt className="text-xs uppercase tracking-wide text-gray-500">{label}</dt>
    <dd
      className={
        mono
          ? 'break-all font-mono text-sm text-gray-900'
          : 'break-words text-sm text-gray-900'
      }
    >
      {value}
    </dd>
  </div>
);
