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
 * A row that claims a screen links to that screen. A row that claims
 * API-only links nowhere: its reason is the destination, and a link
 * to a screen that does not cover the area would contradict the
 * badge it sits next to.
 */

import { Link } from 'react-router-dom';

import { Badge } from '@/components/ui/Badge';

import {
  COVERAGE_MAP,
  COVERAGE_TREATMENT_LABELS,
  countCoverageByTreatment,
  coverageByTreatment,
} from '../lib/coverageMap';
import type { CoverageArea, CoverageTreatment } from '../lib/coverageMap';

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

const CoverageRow = ({ area }: { area: CoverageArea }) => (
  <li
    data-testid={`coverage-${area.id}`}
    className="border-b border-[var(--hodei-border)] px-3 py-2"
  >
    <div className="flex flex-wrap items-center gap-2">
      <span className="text-sm font-medium text-[var(--hodei-text)]">
        {area.label}
      </span>
      <Badge
        variant={TREATMENT_VARIANT[area.treatment]}
        aria-describedby={reasonIdOf(area)}
      >
        {COVERAGE_TREATMENT_LABELS[area.treatment]}
      </Badge>
      {area.treatment !== 'api-only' && (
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
  </li>
);

export const CoverageMap = () => {
  const counts = countCoverageByTreatment();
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
          for a principal the service admits to administration.
        </p>
      </div>

      <p
        className="text-sm text-[var(--hodei-text)]"
        data-testid="coverage-summary"
      >
        {COVERAGE_MAP.length} areas: {counts['in-console']} in the console ·{' '}
        {counts['requires-administration']} requires administration ·{' '}
        {counts['api-only']} API only
      </p>

      {TREATMENT_GROUPS.map(treatment => (
        <div key={treatment}>
          <h4 className="text-sm font-semibold text-[var(--hodei-text)]">
            {COVERAGE_TREATMENT_LABELS[treatment]}
          </h4>
          <ul className="mt-1 list-none">
            {coverageByTreatment(treatment).map(area => (
              <CoverageRow key={area.id} area={area} />
            ))}
          </ul>
        </div>
      ))}
    </section>
  );
};
