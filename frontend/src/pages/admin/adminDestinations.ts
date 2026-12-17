/**
 * The sections of the administration area.
 *
 * This list is the single source of what administration contains: the
 * administration page renders it as destinations, and the access
 * denied notice renders the same list as names — so a principal
 * without the administrator role can know what the area holds and
 * that every section requires it, without a single account datum.
 *
 * Titles, descriptions, destinations and the deployment feature of
 * each section are read from the single action registry
 * (`features/console/lib/actionRegistry`, entries `page.users`,
 * `page.accessPolicies`, `page.policyStudio`, `page.apiTokens`):
 * this file owns only the presentation the registry does not
 * carry — the badge and the icon — so the palette, the
 * administration page and the denied notice can never disagree
 * about what a section is called or where it lives.
 */

import { FlaskConical, KeyRound, Shield, Users } from 'lucide-react';
import type { LucideIcon } from 'lucide-react';

import {
  actionById,
  routeOf,
  type ConsoleAction,
} from '@/features/console/lib/actionRegistry';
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

const sectionOf = (id: string): ConsoleAction => {
  const action = actionById(id);
  if (!action || !routeOf(action)) {
    throw new Error(
      `The administration section ${id} is not in the action registry`
    );
  }
  return action;
};

const featureOf = (action: ConsoleAction): DeploymentFeature | undefined =>
  action.requirement.kind === 'deploymentFeature'
    ? action.requirement.feature
    : undefined;

const users = sectionOf('page.users');
const accessPolicies = sectionOf('page.accessPolicies');
const policyStudio = sectionOf('page.policyStudio');
const apiTokens = sectionOf('page.apiTokens');

export const ADMIN_DESTINATIONS: readonly AdminDestination[] = [
  {
    title: users.title,
    description: users.description,
    to: routeOf(users)!,
    badge: 'Identity',
    icon: Users,
    feature: featureOf(users),
  },
  {
    title: accessPolicies.title,
    description: accessPolicies.description,
    to: routeOf(accessPolicies)!,
    badge: 'Policies',
    icon: Shield,
    feature: featureOf(accessPolicies),
  },
  {
    title: policyStudio.title,
    description: policyStudio.description,
    to: routeOf(policyStudio)!,
    badge: 'Trust',
    icon: FlaskConical,
    feature: featureOf(policyStudio),
  },
  {
    title: apiTokens.title,
    description: apiTokens.description,
    to: routeOf(apiTokens)!,
    badge: 'Credentials',
    icon: KeyRound,
    feature: featureOf(apiTokens),
  },
] as const;
