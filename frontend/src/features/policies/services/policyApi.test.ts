import { beforeEach, describe, expect, it, vi } from 'vitest';
import { apiService } from '@/shared/api/client';
import { iamPolicyService } from './policyApi';
import { tokenService } from '@/features/tokens/services/tokenApi';
import { userService } from '@/features/users/services/userApi';

vi.mock('@/shared/api/client', () => ({
  apiService: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}));

beforeEach(() => vi.resetAllMocks());
describe('IAM policy contract', () => {
  it('uses the separate request contracts and preserves server answers', async () => {
    vi.mocked(apiService.get).mockResolvedValueOnce({
      policies: [{ hrn: 'h1', name: 'one', description: null }],
      page_info: { has_next_page: false },
    });
    expect(await iamPolicyService.list()).toHaveLength(1);
    expect(apiService.get).toHaveBeenCalledWith('/iam/policies', {
      params: { limit: 50, offset: 0 },
    });
    vi.mocked(apiService.post).mockResolvedValueOnce({
      hrn: 'h1',
      name: 'one',
      content: 'permit;',
      description: null,
      attached_principals: [],
    });
    expect((await iamPolicyService.get('h1')).hrn).toBe('h1');
    expect(apiService.post).toHaveBeenLastCalledWith('/iam/policies/get', {
      policy_hrn: 'h1',
    });
    vi.mocked(apiService.post).mockResolvedValueOnce({ hrn: 'h1' });
    await iamPolicyService.create('one', 'permit;', 'desc', ['principal']);
    expect(apiService.post).toHaveBeenLastCalledWith('/iam/policies', {
      policy_id: 'one',
      policy_content: 'permit;',
      description: 'desc',
      attached_principals: ['principal'],
    });
    vi.mocked(apiService.put).mockResolvedValueOnce({ hrn: 'h1' });
    await iamPolicyService.update('h1', 'forbid;', 'desc');
    expect(apiService.put).toHaveBeenCalledWith('/iam/policies/update', {
      policy_hrn: 'h1',
      policy_content: 'forbid;',
      description: 'desc',
    });
    vi.mocked(apiService.delete).mockResolvedValueOnce({ deleted_hrn: 'h1' });
    await iamPolicyService.delete('h1');
    expect(apiService.delete).toHaveBeenCalledWith('/iam/policies/delete', {
      data: { policy_hrn: 'h1' },
    });
  });
  it('propagates permission denial instead of confirming success', async () => {
    const denial = { status: 403, message: 'Denied' };
    vi.mocked(apiService.post).mockRejectedValueOnce(denial);
    await expect(
      iamPolicyService.create('x', 'permit;', '', [])
    ).rejects.toEqual(denial);
  });
  it('never creates simulated users or credentials', async () => {
    await expect(userService.getUsers()).rejects.toThrow('not available');
    await expect(tokenService.getTokens()).rejects.toThrow(
      'no está disponible'
    );
    await expect(tokenService.createToken({ name: 'x', scopes: [] })).rejects.toThrow(
      'no está disponible'
    );
    await expect(tokenService.revokeToken('x')).rejects.toThrow(
      'no está disponible'
    );
  });
});
