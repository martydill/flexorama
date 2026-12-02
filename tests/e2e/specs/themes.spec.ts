import { test, expect } from '@playwright/test';
import { setupAppMock } from '../lib/mocks';

test.describe('Themes', () => {
  test.beforeEach(async ({ page }) => {
    await setupAppMock(page);
  });

  test('defaults to Classic Dark and lists built-in themes', async ({ page }) => {
    await page.goto('/');
    const html = page.locator('html');
    await expect(html).toHaveAttribute('data-theme', 'dark');
    await expect(html).toHaveAttribute('data-scheme', 'dark');

    const select = page.locator('#theme-select');
    await expect(select).toHaveValue('dark');
    await expect(select.locator('option')).toHaveText([
      'Classic Dark',
      'Classic Light',
      'Mission Control',
      'Editorial',
    ]);
  });

  test('switching theme updates tokens and persists across reloads', async ({ page }) => {
    await page.goto('/');
    await page.locator('#theme-select').selectOption('mission-control');

    const html = page.locator('html');
    await expect(html).toHaveAttribute('data-theme', 'mission-control');
    const accent = await page.evaluate(() =>
      getComputedStyle(document.documentElement).getPropertyValue('--accent').trim());
    expect(accent).toBe('#c6f432');

    await page.reload();
    await expect(html).toHaveAttribute('data-theme', 'mission-control');
    await expect(page.locator('#theme-select')).toHaveValue('mission-control');

    await page.locator('#theme-select').selectOption('editorial');
    await expect(html).toHaveAttribute('data-theme', 'editorial');
    await expect(html).toHaveAttribute('data-scheme', 'light');
  });

  test('migrates the legacy light/dark preference', async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem('flexorama-theme', 'light'));
    await page.goto('/');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    await expect(page.locator('#theme-select')).toHaveValue('light');
  });

  test('falls back to the default for an unknown stored theme', async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem('flexorama-theme', 'no-such-theme'));
    await page.goto('/');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
  });
});
