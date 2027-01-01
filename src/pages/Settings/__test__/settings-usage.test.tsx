import React from 'react';
import TestRenderer, { act } from 'react-test-renderer';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import type { AccountUsageProviderInfo, AppSettings } from '../../../types';
import Settings from '../index';

vi.mock('@tauri-apps/api/core', () => ({
    invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/app', () => ({
    getVersion: vi.fn(() => Promise.resolve('0.2.26')),
}));

vi.mock('@tauri-apps/plugin-updater', () => ({
    check: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-opener', () => ({
    openUrl: vi.fn(),
}));

vi.mock('@tauri-apps/api/window', () => ({
    getCurrentWindow: () => ({
        onFocusChanged: vi.fn(() => Promise.resolve(() => {})),
    }),
}));

vi.mock('../../../utils/platform', () => ({
    getPlatformInfo: vi.fn(() => Promise.resolve({ platform: 'macos', display_name: 'macOS' })),
}));

const mockUsage = vi.hoisted(() => ({
    value: {} as Record<string, unknown>,
}));

vi.mock('../../../context/AccountUsageContext', () => ({
    useAccountUsageContext: () => mockUsage.value,
}));

const mockI18n = vi.hoisted(() => ({
    changeLanguage: vi.fn(),
}));

vi.mock('react-i18next', () => ({
    useTranslation: () => ({
        t: (key: string) => key,
        i18n: mockI18n,
    }),
}));

const sampleProviders: AccountUsageProviderInfo[] = [
    {
        id: 'codex',
        display_name: 'Codex',
        enabled: true,
        show_in_menu_bar: true,
        available: true,
        source: 'auth_file',
        confidence: 'high',
        capabilities: ['account_usage', 'account_quota'],
        credential_requirements: [],
        experimental: false,
        default_refresh_interval_secs: 300,
        refresh_interval_secs: 300,
    },
    {
        id: 'claude-code',
        display_name: 'Claude Code',
        enabled: true,
        show_in_menu_bar: false,
        available: true,
        source: 'auth_file',
        confidence: 'high',
        capabilities: ['account_usage', 'account_quota'],
        credential_requirements: [],
        experimental: false,
        default_refresh_interval_secs: 300,
        refresh_interval_secs: 300,
    },
];

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
    return {
        enabled_agents: ['codex'],
        watch_mode: 'realtime',
        keep_days: 90,
        polling_interval_secs: 10,
        language: 'zh-CN',
        color_theme: 'warm',
        behavior_tips_enabled: false,
        menu_bar_quota_mode: 'used',
        ...overrides,
    };
}

async function renderSettings(): Promise<TestRenderer.ReactTestRenderer> {
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    await act(async () => {
        renderer = TestRenderer.create(React.createElement(Settings));
    });
    await act(async () => {
        await Promise.resolve();
    });
    return renderer!;
}

function openUsageTab(renderer: TestRenderer.ReactTestRenderer): void {
    const usageTab = renderer.root.findAllByType('button').find((button) => (
        button.children.includes('settings.usage')
    ));
    expect(usageTab).toBeTruthy();
    act(() => {
        usageTab!.props.onClick();
    });
}

describe('Settings 菜单栏额度显示', () => {
    let currentSettings: AppSettings;

    beforeEach(() => {
        currentSettings = makeSettings();
        mockUsage.value = {
            providers: sampleProviders,
            isLoading: false,
            reload: vi.fn(),
            setEnabled: vi.fn(),
            setMenuBarVisible: vi.fn(),
            saveCredential: vi.fn(),
            clearCredential: vi.fn(),
            snapshots: [],
            authorizingProviders: {},
        };
        vi.mocked(invoke).mockReset();
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === 'get_settings') return currentSettings;
            if (command === 'get_agent_list') return [];
            if (command === 'get_launch_at_login') return false;
            if (command === 'update_settings') {
                const payload = args as { key: string; value: string };
                if (payload.key === 'menu_bar_quota_mode') {
                    currentSettings = { ...currentSettings, menu_bar_quota_mode: payload.value };
                }
                return undefined;
            }
            return undefined;
        });
    });

    it('默认选中已用，并展示菜单栏范围提示与 Provider 列表', async () => {
        const renderer = await renderSettings();
        openUsageTab(renderer);

        const segments = renderer.root.findByProps({ 'aria-label': 'settings.menuBarQuotaMode' });
        const buttons = segments.findAllByType('button');
        expect(buttons).toHaveLength(2);
        expect(buttons[0].children).toContain('settings.used');
        expect(buttons[1].children).toContain('settings.remaining');
        expect(buttons[0].props['aria-pressed']).toBe(true);
        expect(buttons[1].props['aria-pressed']).toBe(false);
        expect(renderer.root.findAllByProps({ className: 'setting-hint' }).some((node) => (
            node.children.includes('settings.menuBarQuotaModeHint')
        ))).toBe(true);
        expect(JSON.stringify(renderer.toJSON())).toContain('Codex');
        expect(JSON.stringify(renderer.toJSON())).toContain('Claude Code');
    });

    it('切换到剩余后立即持久化并刷新选中状态', async () => {
        const renderer = await renderSettings();
        openUsageTab(renderer);

        const remainingButton = renderer.root.findAllByType('button').find((button) => (
            button.children.includes('settings.remaining')
        ));
        expect(remainingButton).toBeTruthy();

        await act(async () => {
            remainingButton!.props.onClick();
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(invoke).toHaveBeenCalledWith('update_settings', {
            key: 'menu_bar_quota_mode',
            value: 'remaining',
        });

        const segments = renderer.root.findByProps({ 'aria-label': 'settings.menuBarQuotaMode' });
        const buttons = segments.findAllByType('button');
        expect(buttons[0].props['aria-pressed']).toBe(false);
        expect(buttons[1].props['aria-pressed']).toBe(true);
    });

    it('读取到 remaining 时默认选中剩余', async () => {
        currentSettings = makeSettings({ menu_bar_quota_mode: 'remaining' });
        const renderer = await renderSettings();
        openUsageTab(renderer);

        const segments = renderer.root.findByProps({ 'aria-label': 'settings.menuBarQuotaMode' });
        const buttons = segments.findAllByType('button');
        expect(buttons[0].props['aria-pressed']).toBe(false);
        expect(buttons[1].props['aria-pressed']).toBe(true);
    });

    it('缺省或非法值回退到已用', async () => {
        currentSettings = makeSettings({ menu_bar_quota_mode: '' });
        const renderer = await renderSettings();
        openUsageTab(renderer);

        const segments = renderer.root.findByProps({ 'aria-label': 'settings.menuBarQuotaMode' });
        const buttons = segments.findAllByType('button');
        expect(buttons[0].props['aria-pressed']).toBe(true);
        expect(buttons[1].props['aria-pressed']).toBe(false);
    });
});
