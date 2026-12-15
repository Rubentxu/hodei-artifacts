import type {
  ApiToken,
  NewApiToken,
  CreatedApiToken,
} from '../types/token.types';

// The served contract carries no credential issuance, listing or revocation
// operation: the identity provider of the deployment owns those credentials.
// A success the API never produced would be a fabricated credential, so the
// service states its unavailability and answers nothing else.
const unavailable = (): never => {
  throw new Error(
    'La gestión de tokens de API no está disponible en este despliegue: el servicio no ofrece emisión, listado ni revocación de credenciales.'
  );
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
