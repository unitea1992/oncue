import { $, browser, expect } from '@wdio/globals';
import { getMockCommand, mockCommands, setReactInput } from './mocks.js';

const E2E_USER = {
  id: 'u1',
  username: 'e2e',
  displayName: 'E2E',
  twoFactorAuthEnabled: false,
};

async function fillLogin(): Promise<void> {
  await setReactInput('login-username', 'e2e');
  await setReactInput('login-password', 'secret');
  await $('button[type="submit"]').click();
}

describe('auth (Layer A)', () => {
  it('ログイン失敗でエラーを表示する', async () => {
    await browser.url('/');
    await mockCommands({ login: { success: false } });
    await fillLogin();
    const loginError = await $('#login-error').getText();
    expect(loginError).toContain('ログインに失敗しました');
    // 現UI仕様: ログイン失敗時も入力は保持される (LoginPageは再マウントしない)。実UI正として固定する。
    await expect($('#login-username')).toHaveValue('e2e');
  });

  it('TOTP二要素認証を完遂できる', async () => {
    await browser.url('/');
    await mockCommands({
      login: { success: true, requiresTwoFactor: ['totp'], username: 'e2e' },
      verify_two_factor: { success: true, user: E2E_USER },
    });
    await fillLogin();
    await expect($('h1')).toHaveText('二要素認証');
    await $('#two-factor-code').setValue('123456');
    await $('button[type="submit"]').click();
    await expect($('[data-testid="cue-title"]')).toHaveText('監視するイベントがありません');
  });

  it('監視開始でログイン状態の失効を受けるとログイン画面へ戻る', async () => {
    await browser.url('/');
    await mockCommands({
      login: { success: true, user: E2E_USER },
      get_config: { theme: 'light', selectedPresetId: 'p1' },
      get_presets: [
        {
          id: 'p1',
          label: 'E2Eイベント',
          groupId: 'g1',
          groupName: 'E2E',
          schedule: { kind: 'once', startsAt: new Date(Date.now() + 24 * 60 * 60_000).toISOString() },
        },
      ],
      get_api_budget_estimate: null,
      get_monitor_status: { state: 'Idle', stopReason: null, config: { presetId: 'p1' } },
    });
    await getMockCommand('start_monitoring')?.mockRejectedValueOnce({
      kind: 'sessionExpired',
      message: 'ログイン状態の有効期限が切れました。ログインし直してください。',
    });

    await fillLogin();
    await $('//button[normalize-space()="今すぐ監視を始める"]').click();

    await expect($('#login-username')).toBeDisplayed();
    const errorText = await $('#login-error').getText();
    expect(errorText).toContain('ログイン状態の有効期限が切れました');
  });

  it('自動開始でログイン状態の失効を受けるとログイン画面へ戻り、再試行しない', async () => {
    await browser.url('/');
    const now = Date.now();
    const eventStart = new Date(now + 2 * 60_000).toISOString();
    await mockCommands({
      login: { success: true, user: E2E_USER },
      get_config: { theme: 'light', selectedPresetId: 'p1' },
      get_presets: [
        {
          id: 'p1',
          label: 'E2Eイベント',
          groupId: 'g1',
          groupName: 'E2E',
          schedule: { kind: 'once', startsAt: eventStart },
        },
      ],
      get_api_budget_estimate: {
        estimatedRequests: 0,
        shouldWarn: false,
        eventStart,
        monitorStart: new Date(now - 60_000).toISOString(),
        monitorEnd: new Date(now + 4 * 60_000).toISOString(),
      },
      get_monitor_status: { state: 'Idle', stopReason: null, config: null },
    });
    const startMock = getMockCommand('start_monitoring');
    await startMock?.mockRejectedValueOnce({
      kind: 'sessionExpired',
      message: 'ログイン状態の有効期限が切れました。ログインし直してください。',
    });

    await fillLogin();

    await $('#login-error').waitForDisplayed();
    expect(await $('#login-error').getText()).toContain('ログイン状態の有効期限が切れました');
    await expect($('#login-username')).toBeDisplayed();
    await startMock?.update();
    expect(startMock?.mock.calls.length).toBe(1);
  });

  it('2FAを取り消してログインに戻れる', async () => {
    await browser.url('/');
    await mockCommands({
      login: { success: true, requiresTwoFactor: ['totp'], username: 'e2e' },
      cancel_two_factor: null,
    });
    await fillLogin();
    await expect($('h1')).toHaveText('二要素認証');
    await $('//button[normalize-space()="ログイン画面に戻る"]').click();
    await expect($('#login-username')).toBeDisplayed();
    const cancelMock = getMockCommand('cancel_two_factor');
    await cancelMock?.update();
    expect(cancelMock?.mock.calls.length).toBe(1);
  });

  it('2FAコード誤り時は2FA画面に留まり再入力できる', async () => {
    await browser.url('/');
    await mockCommands({
      login: { success: true, requiresTwoFactor: ['totp'], username: 'e2e' },
      verify_two_factor: { success: true, user: E2E_USER },
    });
    const verifyMock = getMockCommand('verify_two_factor');
    await verifyMock?.mockRejectedValueOnce(
      '認証コードが正しくないか、有効期限が切れています。\n新しいコードを入力してください。',
    );
    await verifyMock?.mockResolvedValueOnce({ success: true, user: E2E_USER });

    await fillLogin();
    await expect($('h1')).toHaveText('二要素認証');
    await setReactInput('two-factor-code', '000000');
    await $('button[type="submit"]').click();

    await expect($('h1')).toHaveText('二要素認証');
    const errorText = await $('#login-error').getText();
    expect(errorText).toContain('認証コードが正しくないか');

    await setReactInput('two-factor-code', '123456');
    await $('button[type="submit"]').click();
    await expect($('[data-testid="cue-title"]')).toHaveText('監視するイベントがありません');
  });

  it('2FA確認後のセッション破棄時はログイン画面へ戻り再ログインを案内する', async () => {
    await browser.url('/');
    await mockCommands({
      login: { success: true, requiresTwoFactor: ['totp'], username: 'e2e' },
      verify_two_factor: {
        success: false,
        sessionReset: true,
        error: '二要素認証の確認後にユーザー情報を取得できませんでした。もう一度ログインしてください。',
      },
    });
    await fillLogin();
    await expect($('h1')).toHaveText('二要素認証');
    await setReactInput('two-factor-code', '123456');
    await $('button[type="submit"]').click();

    await expect($('#login-username')).toBeDisplayed();
    await expect($('#login-username')).toHaveValue('e2e');
    const errorText = await $('#login-error').getText();
    expect(errorText).toContain('もう一度ログインしてください');
  });
});
