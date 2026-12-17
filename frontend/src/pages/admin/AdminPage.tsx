import { Link } from 'react-router-dom';
import { FlaskConical, KeyRound, Shield, Users } from 'lucide-react';
import { PageHeader } from '@/components/layout/PageHeader';
import { useDeploymentFeature } from '@/features/console/hooks/useConsole';
import type { DeploymentFeature } from '@/features/console/lib/deploymentFeatures';

interface AdminDestination {
  title: string;
  description: string;
  to: string;
  badge: string;
  icon: typeof Shield;
  note?: string;
  /** When set, the destination is offered only if the deployment declares it. */
  feature?: DeploymentFeature;
}

const ADMIN_DESTINATIONS: readonly AdminDestination[] = [
  {
    title: 'User Management',
    description: 'Manage system users, roles, and directory attributes.',
    to: '/admin/users',
    badge: 'Identity',
    icon: Users,
  },
  {
    title: 'Access Policies',
    description: 'Review and manage authorization policies for repositories.',
    to: '/settings/policies',
    badge: 'Policies',
    icon: Shield,
  },
  {
    title: 'Policy Studio',
    description:
      'Edit, validate, simulate and activate the trust policy that decides promotions.',
    to: '/console/policy-studio',
    badge: 'Trust',
    icon: FlaskConical,
  },
  {
    title: 'API Tokens',
    description: 'Manage personal and programmatic API access tokens.',
    to: '/settings/tokens',
    badge: 'Credentials',
    icon: KeyRound,
    feature: 'tokenManagement',
  },
] as const;

const AdminPage = () => {
  // A destination whose feature this deployment does not declare is
  // not offered from here either; while the declaration is unknown
  // the destinations stay as they were.
  const tokenAvailability = useDeploymentFeature('tokenManagement');
  const destinations = ADMIN_DESTINATIONS.filter(
    item => item.feature === undefined || tokenAvailability !== 'unavailable'
  );
  return (
    <div className="space-y-6">
      <PageHeader
        title="Administration"
        subtitle="Platform configuration, registry administration, identity, and access controls."
      />

      <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
        {destinations.map(item => {
          const Icon = item.icon;
          return (
            <Link
              key={item.to}
              to={item.to}
              className="group flex flex-col justify-between rounded-lg border border-[var(--hodei-border)] bg-[var(--hodei-surface)] p-5 shadow-xs transition-colors hover:border-[var(--hodei-teal)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)] focus-visible:ring-offset-2"
            >
              <div>
                <div className="flex items-center justify-between gap-3">
                  <div className="flex items-center gap-3">
                    <span className="inline-flex h-10 w-10 items-center justify-center rounded-md bg-[var(--hodei-surface-muted)] text-[var(--hodei-teal)]">
                      <Icon className="h-5 w-5" aria-hidden="true" />
                    </span>
                    <h2 className="text-lg font-semibold text-[var(--hodei-text)] group-hover:text-[var(--hodei-teal)]">
                      {item.title}
                    </h2>
                  </div>
                  <span className="rounded-full bg-[var(--hodei-surface-muted)] px-2.5 py-0.5 text-xs font-medium text-[var(--hodei-text-muted)]">
                    {item.badge}
                  </span>
                </div>
                <p className="mt-3 text-sm text-[var(--hodei-text-muted)]">
                  {item.description}
                </p>
              </div>
              {item.note && (
                <p className="mt-3 text-xs font-medium text-[var(--hodei-teal)]">
                  {item.note}
                </p>
              )}
            </Link>
          );
        })}
      </div>
    </div>
  );
};

export default AdminPage;
