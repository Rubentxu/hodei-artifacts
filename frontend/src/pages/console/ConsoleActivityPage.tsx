/**
 * The console of the account activity: one chronological line of
 * audit, risk, runtime and artifact usage, scoped from an artifact's
 * detail when the address carries it.
 */

import { useSearchParams } from 'react-router-dom';

import { PageHeader } from '@/components/layout/PageHeader';
import { ActivityTimelineView } from '@/features/console/components/ActivityTimelineView';
import type { ActivityScope } from '@/features/console/components/ActivityTimelineView';

const ConsoleActivityPage = () => {
  const [searchParams] = useSearchParams();
  const scope: ActivityScope = {
    artifactHrn: searchParams.get('artifact_hrn') ?? undefined,
    repository: searchParams.get('repository') ?? undefined,
    digest: searchParams.get('digest') ?? undefined,
  };

  return (
    <div className="p-6">
      <PageHeader
        title="Activity"
        subtitle="What happened on your account, in one chronological line."
      />
      <ActivityTimelineView scope={scope} />
    </div>
  );
};

export default ConsoleActivityPage;
