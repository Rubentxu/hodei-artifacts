import { apiService } from '@/shared/api/client';
import type { Policy, NewPolicy, UpdatePolicy } from '../types/policy.types';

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
};

// The legacy model does not represent the IAM contract and must not report success.
const unavailable = (): never => {
  throw new Error('Use IAM policy management instead.');
};
export const policyService = {
  async getPolicies(): Promise<Policy[]> {
    return unavailable();
  },
  async createPolicy(_data: NewPolicy): Promise<Policy> {
    return unavailable();
  },
  async updatePolicy(_id: string, _data: UpdatePolicy): Promise<Policy> {
    return unavailable();
  },
  async deletePolicy(_id: string): Promise<void> {
    return unavailable();
  },
};
