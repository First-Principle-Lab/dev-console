import { test, expect } from '@playwright/test';
import { boot } from './helpers';

test('CLI Proxy shows cost, tokens, period breakdown and remaining quota', async ({ page }) => {
  await boot(page, {});
  await page.getByTestId('tab-cliproxy').click();
  await expect(page.getByTestId('cliproxy-breakdown-model')).toBeVisible();
  await expect(page.getByTestId('cliproxy-metric-cost')).toHaveAttribute('aria-selected', 'true');
  await page.getByTestId('cliproxy-metric-tokens').click();
  await expect(page.getByRole('heading', { name: 'Daily processed tokens' })).toBeVisible();
  await page.getByTestId('cliproxy-window-1').click();
  await expect(page.getByRole('heading', { name: 'Hourly processed tokens' })).toBeVisible();
  await page.getByRole('tab', { name: 'Hour', exact: true }).click();
  await expect(page.getByTestId('cliproxy-breakdown-time')).toBeVisible();
  await page.getByTestId('cliproxy-metric-limits').click();
  await expect(page.getByTestId('cliproxy-account-0')).toContainText('user@example.com');
  await expect(page.getByTestId('cliproxy-account-0')).toContainText('66%');
  await expect(page.getByTestId('cliproxy-account-0')).toContainText('91%');
  await expect(page.getByTestId('cliproxy-account-1')).toContainText('second@example.com');
  await expect(page.getByTestId('cliproxy-account-1')).toContainText('88%');
  await expect(page.getByTestId('cliproxy-account-1')).toContainText('75%');
  await page.getByTestId('cliproxy-refresh').click();
  await expect(page.getByTestId('cliproxy-refresh')).toBeEnabled();
});

test('missing quota does not hide token history', async ({ page }) => {
  await boot(page, { cliproxy: { limitsError: 'Codex token expired' } });
  await page.getByTestId('tab-cliproxy').click();
  await expect(page.getByTestId('cliproxy-breakdown-model')).toBeVisible();
  await page.getByTestId('cliproxy-metric-limits').click();
  await expect(page.getByText('Codex token expired')).toBeVisible();
});

test('empty data and a failed request are explicit', async ({ page }) => {
  await boot(page, { cliproxy: { records: 'empty' } });
  await page.getByTestId('tab-cliproxy').click();
  await expect(page.getByTestId('cliproxy-breakdown-model')).toContainText('No activity');
  await boot(page, { cliproxy: { fail: 'Usage request unavailable' } });
  await page.getByTestId('tab-cliproxy').click();
  await expect(page.getByTestId('cliproxy-error')).toHaveText('Usage request unavailable');
});

test('pending usage shows loading instead of zero totals', async ({ page }) => {
  // Hold the answer pending long enough that the first frame is the one under test.
  await boot(page, { cliproxy: { delayMs: 2500 } });
  await page.getByTestId('tab-cliproxy').click();
  await expect(page.getByTestId('cliproxy-loading')).toBeVisible();
  // Nothing that could show a total is drawn until the answer lands.
  await expect(page.getByTestId('cliproxy-overview')).toHaveCount(0);
  await expect(page.getByTestId('cliproxy-breakdown-model')).toHaveCount(0);
  await expect(page.getByTestId('cliproxy-overview')).toBeVisible();
  await expect(page.getByTestId('cliproxy-breakdown-model')).toBeVisible();
  await expect(page.getByTestId('cliproxy-loading')).toHaveCount(0);
});

test('an account awaiting sign-in stays visible beside a healthy account after refresh', async ({ page }) => {
  await boot(page, { cliproxy: { accounts: [
    { account: { id: 'one', email: 'one@example.com' }, limits: null, limitsError: 'No access token. Sign in again through CLI Proxy.' },
    { account: { id: 'two', email: 'two@example.com' }, limits: {
      plan: 'plus', checkedAt: new Date().toISOString(),
      windows: [{ id: 'session', kind: 'session', label: 'Session', usedPercent: 24, windowDurationMins: 300 }]
    }, limitsError: null }
  ] } });
  await page.getByTestId('tab-cliproxy').click();
  await page.getByTestId('cliproxy-metric-limits').click();
  await page.getByTestId('cliproxy-refresh').click();
  await expect(page.getByTestId('cliproxy-account-0')).toContainText('Sign in again');
  await expect(page.getByTestId('cliproxy-account-1')).toContainText('76%');
});
