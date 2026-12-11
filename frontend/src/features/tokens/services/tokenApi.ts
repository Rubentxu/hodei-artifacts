import type {
  ApiToken,
  NewApiToken,
  CreatedApiToken,
} from '../types/token.types';

// The service exposes no credential issuance or revocation contract.
const unavailable = (): never => {
  throw new Error('Token management is not available in this deployment.');
};
class TokenService {
  async getTokens(): Promise<ApiToken[]> {
    return unavailable();
  }
  async createToken(_data: NewApiToken): Promise<CreatedApiToken> {
    return unavailable();
  }
  async revokeToken(_id: string): Promise<void> {
    return unavailable();
  }
}
export const tokenService = new TokenService();
