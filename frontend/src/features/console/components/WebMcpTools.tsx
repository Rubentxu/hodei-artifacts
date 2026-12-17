/**
 * The WebMCP bridge of the authenticated layout (HSP-531).
 *
 * Mounted beside the command palette, it registers the read tools
 * derived in `../lib/webMcp` on the page's WebMCP runtime — and
 * only there. Detection is the first thing it does, a plain
 * synchronous read of `document.modelContext` (with the legacy
 * `navigator.modelContext` fallback): where no runtime
 * exists (every ordinary browser today) this component renders
 * nothing, asks for nothing and registers nothing, so the console
 * is exactly the console it was without it. The capabilities query
 * that feeds the availability signals is enabled only when a
 * runtime is present and a session is open.
 *
 * Registration follows the session: it happens when sign-in opens
 * one, the disposal runs when the session changes or ends, and a
 * signed-out page never holds tools. Executors read the live
 * session and signals again at call time (see `webMcp`), so a tool
 * left registered by a stale effect still refuses instead of
 * answering for a principal who is no longer there.
 */

import { useEffect, useMemo, useRef } from 'react';

import { useAuthStore } from '@/shared/stores/auth.store';
import { useCapabilities } from '../hooks/useConsole';
import type { ActionAvailabilitySignals } from '../lib/actionRegistry';
import {
  deploymentFeatureAvailability,
  type DeploymentFeature,
  type DeploymentFeatureAvailability,
} from '../lib/deploymentFeatures';
import {
  detectWebMcpModelContext,
  registerWebMcpReadTools,
} from '../lib/webMcp';

export const WebMcpTools = () => {
  const isAuthenticated = useAuthStore(state => state.isAuthenticated);
  const token = useAuthStore(state => state.token);
  const sessionEpoch = useAuthStore(state => state.sessionEpoch);
  const administrativeCapability = useAuthStore(
    state => state.administrativeCapability
  );

  // Feature detection, before any query: absent runtime, no asks.
  const context = useMemo(() => detectWebMcpModelContext(), []);
  const runtimePresent = context !== undefined;
  const signedIn = isAuthenticated && Boolean(token);

  const capabilities = useCapabilities(runtimePresent && signedIn);

  const featureAvailability = (
    feature: DeploymentFeature
  ): DeploymentFeatureAvailability | 'pending' => {
    if (capabilities.isPending) return 'pending';
    if (capabilities.error) return 'unknown';
    return deploymentFeatureAvailability(capabilities.data, feature);
  };

  const signalsRef = useRef<ActionAvailabilitySignals>({
    administrativeCapability: 'unknown',
    deploymentFeatures: {
      tokenManagement: 'pending',
      profileManagement: 'pending',
      userManagement: 'pending',
      investigations: 'pending',
      trustedPublishers: 'pending',
    },
  });
  signalsRef.current = {
    administrativeCapability,
    deploymentFeatures: {
      tokenManagement: featureAvailability('tokenManagement'),
      profileManagement: featureAvailability('profileManagement'),
      userManagement: featureAvailability('userManagement'),
      investigations: featureAvailability('investigations'),
      trustedPublishers: featureAvailability('trustedPublishers'),
    },
  };

  useEffect(() => {
    if (!context) return;
    const dispose = registerWebMcpReadTools({
      context,
      getSignals: () => signalsRef.current,
      isSignedIn: () => {
        const state = useAuthStore.getState();
        return state.isAuthenticated && Boolean(state.token);
      },
    });
    return dispose;
  }, [context, signedIn, sessionEpoch]);

  return null;
};
