import React from 'react';
import TestRenderer, { act } from 'react-test-renderer';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import type { AppSettings } from '../../../types';
import Settings from '../index';

vi.mock('@tauri-apps/api/core', () => ({
    invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/app', () => ({
    getVersion: vi.fn(() => Promise.resolve('0.2.26')),
}));

vi.mock('@tauri-apps/api/window', () => ({
    getCurrentWindow: () => ({
        onFocusChanged: vi.fn(() => Promise.resolve(() => {})),
    }),
}));

vi.mock('@tauri-apps/plugin-updater', () => ({
    check: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-opener', () => ({
    openUrl: vi.fn(),
}));

vi.mock('../../../utils/platform', () => ({
    getPlatformInfo: vi.fn(() => Promise.resolve({ platform: 'macos', display_name: 'macOS' })),
}));

vi.mock('../../../context/AccountUsageContext', () => ({
    useAccountUsageContext: () => ({
        providers: [],
        isLoading: false,
        reload: vi.fn(),
        setEnabled: vi.fn(),
        setMenuBarVisible: vi.fn(),
        saveCredential: vi.fn(),
        clearCredential: vi.fn(),
        snapshots: [],
        authorizingProviders: {},
    }),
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

const defaultSettings: AppSettings = {
    enabled_agents: ['codex'],
    watch_mode: 'realtime',
    keep_days: 90,
    polling_interval_secs: 10,
    language: 'zh-CN',
    color_theme: 'warm',
    behavior_tips_enabled: false,
    menu_bar_quota_mode: 'used',
};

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

function launchToggle(renderer: TestRenderer.ReactTestRenderer) {
    return renderer.root.findByProps({ 'aria-label': 'settings.launchAtLogin' });
}

describe('Settings 开机启动', () => {
    let osEnabled: boolean;

    beforeEach(() => {
        osEnabled = false;
        vi.mocked(invoke).mockReset();
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === 'get_settings') return defaultSettings;
            if (command === 'get_agent_list') return [];
            if (command === 'get_launch_at_login') return osEnabled;
            if (command === 'set_launch_at_login') {
                osEnabled = Boolean((args as { enabled: boolean }).enabled);
                return osEnabled;
            }
            return undefined;
        });
    });

    it('默认关闭，并以单行标签展示开机启动开关', async () => {
        const renderer = await renderSettings();
        const toggle = launchToggle(renderer);
        const markup = JSON.stringify(renderer.toJSON());

        expect(toggle.props.checked).toBe(false);
        expect(markup).toContain('settings.launchAtLogin');
        expect(markup).not.toContain('settings.launchAtLoginHint');
        expect(invoke).toHaveBeenCalledWith('get_launch_at_login');
    });

    it('打开开关后立即写入系统状态', async () => {
        const renderer = await renderSettings();

        await act(async () => {
            launchToggle(renderer).props.onChange();
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(invoke).toHaveBeenCalledWith('set_launch_at_login', { enabled: true });
        expect(launchToggle(renderer).props.checked).toBe(true);
    });

    it('读取到系统已开启时显示为打开', async () => {
        osEnabled = true;
        const renderer = await renderSettings();

        expect(launchToggle(renderer).props.checked).toBe(true);
    });

    it('启用失败时保持关闭并展示错误反馈', async () => {
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === 'get_settings') return defaultSettings;
            if (command === 'get_agent_list') return [];
            if (command === 'get_launch_at_login') return false;
            if (command === 'set_launch_at_login') {
                throw new Error('denied');
            }
            return undefined;
        });

        const renderer = await renderSettings();

        await act(async () => {
            launchToggle(renderer).props.onChange();
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(launchToggle(renderer).props.checked).toBe(false);
        expect(JSON.stringify(renderer.toJSON())).toContain('settings.saveFailed');
    });
});
