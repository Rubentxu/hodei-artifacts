import type {
  User,
  UserProfile,
  UpdateUserProfile,
  NewUser,
  UpdateUser,
} from '../types/user.types';

// Identity management belongs to the deployment's identity provider, not this API.
const unavailable = (): never => {
  throw new Error(
    'User and profile management is not available in this deployment.'
  );
};
class UserService {
  async getUsers(): Promise<User[]> {
    return unavailable();
  }
  async createUser(_data: NewUser): Promise<User> {
    return unavailable();
  }
  async updateUser(_id: string, _data: UpdateUser): Promise<User> {
    return unavailable();
  }
  async getMyProfile(): Promise<UserProfile> {
    return unavailable();
  }
  async updateMyProfile(_data: UpdateUserProfile): Promise<UserProfile> {
    return unavailable();
  }
}
export const userService = new UserService();
