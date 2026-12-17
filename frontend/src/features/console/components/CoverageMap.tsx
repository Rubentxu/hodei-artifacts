/**
 * The console coverage map: what of the served contract has a screen
 * here, what is API-only, and what needs administration.
 *
 * Every row is read out of the registry in `../lib/coverageMap` — the
 * single source of the statement — and rendered with the same badge
 * pattern the capability matrix uses: the badge names the treatment
 * and its reason is tied to it with `aria-describedby`, readable by
 * eye and by assistive technology alike.
 *
 * A row that claims a screen links to that screen only when the
 * current signals let this account open it here: the deployment
 * declaration (`deploymentFeatures`) decides whether the installation
 * offers the area, and the administrative admission decides the
 * account dimension where the treatment asks for it. A row whose
 * area this deployment does not offer, or that this account may not
 * open, links nowhere and says why — an absent function never
 * invites a management that cannot happen. Where a signal has not
 * answered yet, the row names what is still missing instead of
 * guessing. A row that claims API-only links nowhere: its reason and
 * its served operations (`METHOD path`) are the destination, and a
 * link to a screen that does not cover the area would contradict the
 * badge it sits next to.
 */

import { useEffect } from 'react';
import { Link } from 'react-router-dom';

import { Badge } from '@/components/ui/Badge';
import { useAuthStore } from '@/shared/stores/auth.store';

import { useDeploymentFeature } from '../hooks/useConsole';
import {
  COVERAGE_MAP,
  COVERAGE_TREATMENT_LABELS,
  countCoverageByTreatment,
  coverageByTreatment,
  resolveCoverageAvailability,
  type CoverageArea,
  type CoverageAvailability,
  type CoverageAvailabilitySignals,
  type CoverageTreatment,
} from '../lib/coverageMap';

/** The badge of a treatment. */
const TREATMENT_VARIANT: Record<
  CoverageTreatment,
  'success' | 'warning' | 'secondary'
> = {
  'in-console': 'success',
  'api-only': 'secondary',
  'requires-administration': 'warning',
};

/** The groups of the map, in reading order. */
const TREATMENT_GROUPS: CoverageTreatment[] = [
  'in-console',
  'requires-administration',
  'api-only',
];

const reasonIdOf = (area: CoverageArea): string => `coverage-${area.id}-reason`;

const availabilityIdOf = (area: CoverageArea): string =>
  `coverage-${area.id}-availability`;

/** Whether the row may invite opening its screen under its resolution. */
const invitableOf = (availability: CoverageAvailability): boolean =>
  availability.kind === 'can-open' ||
  (availability.kind === 'unconfirmed' && availability.invitable);

/** The availability note a row states, when it has one to state. */
const noteOf = (availability: CoverageAvailability): string | undefined =>
  availability.kind === 'no-screen' ? undefined : availability.note;

const CoverageRow = ({
  area,
  signals,
}: {
  area: CoverageArea;
  signals: CoverageAvailabilitySignals;
}) => {
  const availability = resolveCoverageAvailability(area, signals);
  const note = noteOf(availability);
  const showLink = invitableOf(availability);
  return (
    <li
      data-testid={`coverage-${area.id}`}
      data-availability={availability.kind}
      className="border-b border-[var(--hodei-border)] px-3 py-2"
    >
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-sm font-medium text-[var(--hodei-text)]">
          {area.label}
        </span>
        <Badge
          variant={TREATMENT_VARIANT[area.treatment]}
          aria-describedby={
            note
              ? `${reasonIdOf(area)} ${availabilityIdOf(area)}`
              : reasonIdOf(area)
          }
        >
          {COVERAGE_TREATMENT_LABELS[area.treatment]}
        </Badge>
        {showLink && area.treatment !== 'api-only' && (
          <Link
            to={area.link}
            className="text-sm font-medium text-[var(--hodei-link)] hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)]"
          >
            {area.linkLabel}
          </Link>
        )}
      </div>
      <p
        id={reasonIdOf(area)}
        className="mt-1 max-w-2xl text-xs text-[var(--hodei-text-muted)]"
      >
        {area.reason}
      </p>
      {note && (
        <p
          id={availabilityIdOf(area)}
          data-testid={`coverage-${area.id}-availability`}
          className="mt-1 max-w-2xl text-xs text-[var(--hodei-text-muted)]"
        >
          {note}
        </p>
      )}
      {area.treatment === 'api-only' && area.operations.length > 0 && (
        <p
          data-testid={`coverage-${area.id}-operations`}
          className="mt-1 font-mono text-xs text-[var(--hodei-text-muted)]"
        >
          {area.operations.join(' · ')}
        </p>
      )}
    </li>
  );
};

export const CoverageMap = () => {
  const counts = countCoverageByTreatment();
  const administrativeCapability = useAuthStore(
    state => state.administrativeCapability
  );
  const probeAdministrativeCapability = useAuthStore(
    state => state.probeAdministrativeCapability
  );
  const investigationsAvailability = useDeploymentFeature('investigations');
  const trustedPublishersAvailability =
    useDeploymentFeature('trustedPublishers');

  // The map reads the same admission verdict the gates read: ask
  // once when it has not been asked yet instead of guessing here.
  useEffect(() => {
    if (administrativeCapability !== 'unknown') return;
    void probeAdministrativeCapability();
  }, [administrativeCapability, probeAdministrativeCapability]);

  const signals: CoverageAvailabilitySignals = {
    administrativeCapability,
    deploymentFeatures: {
      investigations: investigationsAvailability,
      trustedPublishers: trustedPublishersAvailability,
    },
  };

  const resolutions = COVERAGE_MAP.map(area =>
    resolveCoverageAvailability(area, signals)
  );
  const notOpenable = resolutions.filter(
    resolution => resolution.kind === 'cannot-open'
  ).length;
  const unconfirmed = resolutions.filter(
    resolution => resolution.kind === 'unconfirmed'
  ).length;

  return (
    <section
      aria-labelledby="coverage-map-heading"
      className="flex flex-col gap-3"
    >
      <div>
        <h3
          id="coverage-map-heading"
          className="text-base font-semibold text-[var(--hodei-text)]"
        >
          Console coverage map
        </h3>
        <p className="mt-1 text-sm text-[var(--hodei-text-muted)]">
          Where every area of the served contract lives in this console. In the
          console links to the real screen. API only has no screen: the reason
          under the badge is the destination. Requires administration opens only
          for a principal the service admits to administration. Where this
          deployment does not offer an area, or your account may not open it,
          the row says so instead of linking; where a check has not answered
          yet, the row names what is still missing.
        </p>
      </div>

      <p
        className="text-sm text-[var(--hodei-text)]"
        data-testid="coverage-summary"
      >
        {COVERAGE_MAP.length} areas: {counts['in-console']} in the console ·{' '}
        {counts['requires-administration']} requires administration ·{' '}
        {counts['api-only']} API only
        {notOpenable > 0 && <> · {notOpenable} not openable here</>}
        {unconfirmed > 0 && <> · {unconfirmed} not yet checked</>}
      </p>

      {TREATMENT_GROUPS.map(treatment => (
        <div key={treatment}>
          <h4 className="text-sm font-semibold text-[var(--hodei-text)]">
            {COVERAGE_TREATMENT_LABELS[treatment]}
          </h4>
          <ul className="mt-1 list-none">
            {coverageByTreatment(treatment).map(area => (
              <CoverageRow key={area.id} area={area} signals={signals} />
            ))}
          </ul>
        </div>
      ))}
    </section>
  );
};
