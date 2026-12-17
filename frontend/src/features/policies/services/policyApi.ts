import { apiService } from '@/shared/api/client';

// IAM policies are addressed by canonical HRN; the trust-policy studio is a separate surface.
export interface IamPolicySummary {
  hrn: string;
  name: string;
  description: string | null;
}
export interface IamPolicy extends IamPolicySummary {
  content: string;
  attached_principals: string[];
}
interface IamPolicyResult {
  hrn: string;
  content: string;
  description: string | null;
}
interface IamPolicyPage {
  policies: IamPolicySummary[];
  page_info: { has_next_page: boolean };
}
/** The decision the service reached for one simulated request. */
export interface IamEvaluationResult {
  decision: boolean;
  reason: string;
  determining_policies: string[];
  policy_ids_evaluated: string[];
  schema_version?: string | null;
}
const path = '/iam/policies';
export const iamPolicyService = {
  list: async (): Promise<IamPolicySummary[]> => {
    const policies: IamPolicySummary[] = [];
    const limit = 50;
    for (;;) {
      const page = await apiService.get<IamPolicyPage>(path, {
        params: { limit, offset: policies.length },
      });
      policies.push(...page.policies);
      if (!page.page_info.has_next_page) return policies;
      if (page.policies.length === 0)
        throw new Error('Invalid IAM policy pagination response.');
    }
  },
  get: (hrn: string) =>
    apiService.post<IamPolicy>(`${path}/get`, { policy_hrn: hrn }),
  create: (
    policy_id: string,
    policy_content: string,
    description: string,
    attached_principals: string[]
  ) =>
    apiService.post<IamPolicyResult>(path, {
      policy_id,
      policy_content,
      description,
      attached_principals,
    }),
  update: (policy_hrn: string, policy_content: string, description: string) =>
    apiService.put<IamPolicyResult>(`${path}/update`, {
      policy_hrn,
      policy_content,
      description,
    }),
  delete: (policy_hrn: string) =>
    apiService.delete<{ deleted_hrn: string }>(`${path}/delete`, {
      data: { policy_hrn },
    }),
  // Ask the service what it would decide about a principal, an action
  // and a resource, against the policies attached to that principal.
  // The evaluation persists nothing and audits no decision: it is a
  // question, not an act.
  evaluate: (principal_hrn: string, action: string, resource_hrn: string) =>
    apiService.post<IamEvaluationResult>('/iam/evaluate', {
      principal_hrn,
      action,
      resource_hrn,
    }),
};
