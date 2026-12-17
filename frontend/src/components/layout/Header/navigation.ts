import {
  canonicalNavActions,
  routeOf,
  type CanonicalAreaId,
} from '@/features/console/lib/actionRegistry';

export type CanonicalNavId = CanonicalAreaId;

export interface CanonicalNavItem {
  id: CanonicalNavId;
  label: string;
  to: string;
}

/**
 * Canonical 4-area product navigation.
 *
 * Derived from the single action registry
 * (`features/console/lib/actionRegistry`): the labels and routes
 * rendered here are the registry titles and destinations of the
 * four pages that carry a `navArea`, in registry order. This file
 * owns only which area a path belongs to (`isNavItemActive`).
 */
export const CANONICAL_NAV_ITEMS: readonly CanonicalNavItem[] =
  canonicalNavActions().map(action => ({
    id: action.navArea,
    label: action.title,
    to: routeOf(action) ?? '/',
  }));

/**
 * Determines which canonical navigation area corresponds to the current path.
 */
export function isNavItemActive(
  pathname: string,
  itemId: CanonicalNavId
): boolean {
  switch (itemId) {
    case 'overview':
      return (
        pathname === '/' ||
        pathname === '/dashboard' ||
        pathname === '/overview' ||
        pathname === '/console/usage' ||
        pathname.startsWith('/console/activity')
      );
    case 'repositories':
      return pathname.startsWith('/console/repositories');
    case 'artifacts':
      return (
        pathname.startsWith('/console/browse') ||
        pathname.startsWith('/console/packages') ||
        pathname.startsWith('/artifacts') ||
        pathname.startsWith('/search')
      );
    case 'administration':
      return (
        pathname.startsWith('/admin') ||
        pathname.startsWith('/settings') ||
        pathname.startsWith('/console/policy-studio') ||
        pathname.startsWith('/policies') ||
        pathname.startsWith('/openapi-demo')
      );
  }
}
