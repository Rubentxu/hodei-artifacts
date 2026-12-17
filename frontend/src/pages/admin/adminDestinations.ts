/**
 * The sections of the administration area.
 *
 * This list is the single source of what administration contains: the
 * administration page renders it as destinations, and the access
 * denied notice renders the same list as names — so a principal
 * without the administrator role can know what the area holds and
 * that every section requires it, without a single account datum.
 */

import { FlaskConical, KeyRound, Shield, Users } from 'lucide-react';
import type { LucideIcon } from 'lucide-react';

import type { DeploymentFeature } from '@/features/console/lib/deploymentFeatures';

export interface AdminDestination {
  title: string;
  description: string;
  to: string;
  badge: string;
  icon: LucideIcon;
  note?: string;
  /** When set, the destination is offered only if the deployment declares it. */
  feature?: DeploymentFeature;
}

export const ADMIN_DESTINATIONS: readonly AdminDestination[] = [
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
