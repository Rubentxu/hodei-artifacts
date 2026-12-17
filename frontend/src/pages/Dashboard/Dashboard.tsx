import { Link } from 'react-router-dom';
import { Card } from '@/components/ui/Card';
import { PageHeader } from '@/components/layout/PageHeader';
import { AccountUsageSummary } from '@/features/console/components/AccountUsageSummary';

// WCAG 2.5.8: a 24px minimum touch target height, without enlarging the type.
const touchLinkClass =
  'inline-flex min-h-6 items-center text-[var(--hodei-link)] underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--hodei-surface)]';

const Dashboard = () => (
  <div className="space-y-6">
    <PageHeader
      title="Dashboard"
      subtitle="Overview of your artifact repositories"
    />
    <AccountUsageSummary />
    <Card className="p-6" data-testid="dashboard-access-card">
      <h2 className="text-lg font-semibold">Access management</h2>
      <p className="mt-2 text-sm text-[var(--hodei-text-muted)]">
        Review and manage the IAM Cedar access control policies for your
        account.
      </p>
      <nav aria-label="Access management" className="mt-4">
        <Link
          className={touchLinkClass}
          to="/settings/policies"
          data-testid="dashboard-access-policies-link"
        >
          IAM access policies
        </Link>
      </nav>
    </Card>
    <Card className="p-6" data-testid="dashboard-explore-card">
      <h2 className="text-lg font-semibold">Explore the registry</h2>
      <p className="mt-2 text-sm text-[var(--hodei-text-muted)]">
        Browse repositories and artifacts, and review the activity recorded on
        your account. Popularity and download statistics are not available in
        this console.
      </p>
      <nav
        aria-label="Registry navigation"
        className="mt-4 flex flex-wrap gap-4"
      >
        <Link
          className={touchLinkClass}
          to="/console/repositories"
          data-testid="dashboard-repositories-link"
        >
          Repositories
        </Link>
        <Link
          className={touchLinkClass}
          to="/console/browse"
          data-testid="dashboard-browse-link"
        >
          Browse artifacts
        </Link>
        <Link
          className={touchLinkClass}
          to="/console/activity"
          data-testid="dashboard-activity-link"
        >
          Account activity
        </Link>
      </nav>
    </Card>
  </div>
);

export default Dashboard;
