import React, { createContext, useCallback, useContext, useEffect, useRef, useState } from 'react';
import {
  api,
  formatInvokeError,
  TWO_FACTOR_METHODS,
  type CurrentUser,
  type TwoFactorMethod,
} from '../../lib/tauri';

interface AuthContextType {
  user: CurrentUser | null;
  isAuthenticated: boolean;
  loading: boolean;
  error: string | null;
  /** 未確定の2FA方式一覧。nullなら2FA待ちではない。 */
  requiresTwoFactor: string[] | null;
  pendingUsername: string;
  supportedMethods: TwoFactorMethod[];
  unsupportedMethods: string[];
  login: (username: string, password: string, rememberSession: boolean) => Promise<boolean>;
  verifyTwoFactor: (code: string, method: TwoFactorMethod, rememberSession: boolean) => Promise<boolean>;
  logout: () => Promise<void>;
  /** 2FA待ちの取消。バックエンドの未確定Cookieを破棄し、ログイン入力は保持する。 */
  cancelTwoFactor: () => Promise<void>;
  /** ログイン状態の失効を受けてログイン画面へ戻し、理由を表示する。 */
  expireSession: (err: unknown) => void;
  clearError: () => void;
}

const TWO_FACTOR_FAILED = '確認コードが違うか、有効期限が切れています。\n新しいコードを入力してください。';
const TWO_FACTOR_SESSION_RESET = '認証状態をリセットしました。\nお手数ですが、もう一度ログインしてください。';
const SESSION_EXPIRED = 'ログイン状態の有効期限が切れました。ログインし直してください。';

const AuthContext = createContext<AuthContextType | undefined>(undefined);

export function AuthProvider({ children }: { children: React.ReactNode }) {
  const [user, setUser] = useState<CurrentUser | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [requiresTwoFactor, setRequiresTwoFactor] = useState<string[] | null>(null);
  const [pendingUsername, setPendingUsername] = useState('');
  const cancelInFlightRef = useRef<Promise<void> | null>(null);

  const checkSession = useCallback(async () => {
    try {
      setLoading(true);
      setUser(await api.auth.checkSession());
    } catch (err) {
      setError(formatInvokeError(err, '保存したログイン状態を確認できませんでした。\nもう一度ログインしてください。'));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    checkSession();
  }, [checkSession]);

  const login = useCallback(async (username: string, password: string, rememberSession: boolean) => {
    try {
      setLoading(true);
      setError(null);
      setRequiresTwoFactor(null);
      setPendingUsername('');

      if (cancelInFlightRef.current) {
        await cancelInFlightRef.current;
      }

      const result = await api.auth.login(username, password, rememberSession);
      if (result.user) {
        setUser(result.user);
        return true;
      }
      if (result.requiresTwoFactor && result.requiresTwoFactor.length > 0) {
        setRequiresTwoFactor(result.requiresTwoFactor);
        setPendingUsername(result.username || username);
        return true;
      }
      setError('ログインに失敗しました。\n時間をおいて、もう一度試してください。');
      return false;
    } catch (err) {
      setError(formatInvokeError(err, 'ログインに失敗しました。\n時間をおいて、もう一度試してください。'));
      return false;
    } finally {
      setLoading(false);
    }
  }, []);

  const verifyTwoFactor = useCallback(
    async (code: string, method: TwoFactorMethod, rememberSession: boolean) => {
      try {
        setLoading(true);
        setError(null);
        const result = await api.auth.verifyTwoFactor(code, method, rememberSession);
        if (result.success && result.user) {
          setUser(result.user);
          setRequiresTwoFactor(null);
          setPendingUsername('');
          return true;
        }
        if (result.sessionReset) {
          setRequiresTwoFactor(null);
          setPendingUsername('');
          setError(result.error || TWO_FACTOR_SESSION_RESET);
          return false;
        }
        setError(result.error || TWO_FACTOR_FAILED);
        return false;
      } catch (err) {
        setError(formatInvokeError(err, TWO_FACTOR_FAILED));
        return false;
      } finally {
        setLoading(false);
      }
    },
    [],
  );

  const logout = useCallback(async () => {
    try {
      setLoading(true);
      await api.auth.logout();
      setUser(null);
      setError(null);
      setRequiresTwoFactor(null);
      setPendingUsername('');
    } catch (err) {
      setError(formatInvokeError(err, 'ログアウトできませんでした。\nもう一度試してください。'));
    } finally {
      setLoading(false);
    }
  }, []);

  const cancelTwoFactor = useCallback(async () => {
    setLoading(true);
    const pending = (async () => {
      try {
        await api.auth.cancelTwoFactor();
      } catch {
        // IPC失敗時もログイン入力画面へ戻せるようにする。
      }
    })();
    cancelInFlightRef.current = pending;
    try {
      await pending;
    } finally {
      if (cancelInFlightRef.current === pending) {
        cancelInFlightRef.current = null;
      }
      setRequiresTwoFactor(null);
      setPendingUsername('');
      setError(null);
      setLoading(false);
    }
  }, []);

  const expireSession = useCallback((err: unknown) => {
    setUser(null);
    setRequiresTwoFactor(null);
    setPendingUsername('');
    setError(formatInvokeError(err, SESSION_EXPIRED));
  }, []);

  const clearError = useCallback(() => {
    setError(null);
  }, []);

  const supportedMethods = (requiresTwoFactor ?? []).filter((m): m is TwoFactorMethod =>
    (TWO_FACTOR_METHODS as readonly string[]).includes(m),
  );
  const unsupportedMethods = (requiresTwoFactor ?? []).filter(
    (m) => !(TWO_FACTOR_METHODS as readonly string[]).includes(m),
  );

  const value: AuthContextType = {
    user,
    isAuthenticated: !!user,
    loading,
    error,
    requiresTwoFactor,
    pendingUsername,
    supportedMethods,
    unsupportedMethods,
    login,
    verifyTwoFactor,
    logout,
    cancelTwoFactor,
    expireSession,
    clearError,
  };

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth() {
  const context = useContext(AuthContext);
  if (!context) throw new Error('useAuth must be used within AuthProvider');
  return context;
}
