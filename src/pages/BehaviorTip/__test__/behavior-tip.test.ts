import { describe, expect, it } from 'vitest';
import type { TFunction } from 'i18next';
import {
    agentIcon,
    agentLabel,
    kindClass,
    localizedTipSummary,
    localizedTipTitle,
    shouldAutoHide,
} from '../index';
import en from '../../../i18n/locales/en.json';
import zhCN from '../../../i18n/locales/zh-CN.json';
import type { BehaviorTip } from '../../../types';

/**
 * 用指定语言的真实提醒文案模拟页面翻译函数
 */
function makeTranslator({ title, summary }: typeof en.behaviorTip): TFunction {
    const sections: Record<string, Record<string, string>> = { title, summary };
    return ((key: string, options?: { defaultValue?: string; reason?: string }) => {
        const [, section, name] = key.split('.');
        const value = sections[section]?.[name] ?? options?.defaultValue ?? key;
        return options?.reason ? value.replace('{{reason}}', options.reason) : value;
    }) as TFunction;
}

const t = makeTranslator(zhCN.behaviorTip);
const translateEn = makeTranslator(en.behaviorTip);

function makeTip(overrides: Partial<BehaviorTip> = {}): BehaviorTip {
    return {
        key: 'tip-1',
        agent_name: 'codex',
        session_id: 'session-1',
        kind: 'permission_requested',
        timestamp: '2026-06-01T10:00:00Z',
        title: 'Permission needed',
        summary: 'Codex is waiting for permission',
        ...overrides,
    };
}

describe('BehaviorTip helpers', () => {
    it('映射 Agent 展示名', () => {
        expect(agentLabel('codex')).toBe('Codex');
        expect(agentLabel('opencode')).toBe('OpenCode');
        expect(agentLabel('mimocode')).toBe('MiMoCode');
        expect(agentLabel('custom-agent')).toBe('custom-agent');
    });

    it('优先映射 Agent SVG 图标', () => {
        expect(agentIcon('codex')).toContain('svg');
        expect(agentIcon('opencode')).toContain('svg');
        expect(agentIcon('mimocode')).toContain('svg');
        expect(agentIcon('custom-agent')).toBeNull();
    });

    it('按事件类型映射视觉状态', () => {
        expect(kindClass('permission_requested')).toBe('permission');
        expect(kindClass('question_requested')).toBe('permission');
        expect(kindClass('question_resolved')).toBe('neutral');
        expect(kindClass('run_completed')).toBe('success');
        expect(kindClass('run_failed')).toBe('warning');
        expect(kindClass('run_aborted')).toBe('warning');
        expect(kindClass('tool_error')).toBe('warning');
    });

    it('只在存在正数自动隐藏时间时自动隐藏', () => {
        expect(shouldAutoHide(makeTip({ auto_hide_ms: 5000 }))).toBe(true);
        expect(shouldAutoHide(makeTip({ auto_hide_ms: 0 }))).toBe(false);
        expect(shouldAutoHide(makeTip())).toBe(false);
    });

    it('本地化已知标题和摘要', () => {
        const tip = makeTip();

        expect(localizedTipTitle(t, tip)).toBe('需要你确认');
        expect(localizedTipSummary(t, tip)).toBe('Codex 正在等待权限确认');
    });

    it.each([
        ['run_failed', 'Run failed', '运行失败', 'OpenCode failed the current turn', 'OpenCode 的当前轮次运行失败'],
        ['run_aborted', 'Run stopped', '运行已停止', 'OpenCode stopped the current turn', 'OpenCode 停止了当前轮次'],
        ['permission_requested', 'Permission needed', '需要你确认', 'OpenCode is waiting for permission', 'OpenCode 正在等待权限确认'],
        ['question_requested', 'Answer needed', '需要你回答', 'OpenCode is waiting for an answer', 'OpenCode 正在等待回答'],
    ] as const)('本地化 OpenCode %s 的标题和摘要', (kind, titleEn, titleZh, summary, summaryZh) => {
        const tip = makeTip({ agent_name: 'opencode', kind, title: 'Fallback title', summary });

        expect(localizedTipTitle(translateEn, tip)).toBe(titleEn);
        expect(localizedTipTitle(t, tip)).toBe(titleZh);
        expect(localizedTipSummary(translateEn, tip)).toBe(summary);
        expect(localizedTipSummary(t, tip)).toBe(summaryZh);
    });

    it('保留未知动态摘要，避免误翻', () => {
        const tip = makeTip({
            kind: 'tool_error',
            title: 'Tool error',
            summary: 'Custom tool failed',
        });

        expect(localizedTipSummary(t, tip)).toBe('Custom tool failed');
    });

    it('本地化带原因的 Codex 中断摘要', () => {
        const tip = makeTip({
            kind: 'run_aborted',
            title: 'Run stopped',
            summary: 'Codex stopped the current turn: user canceled',
        });

        expect(localizedTipSummary(t, tip)).toBe('Codex 停止了当前轮次：user canceled');
    });

    it('本地化 MiMoCode 完成摘要', () => {
        const tip = makeTip({
            agent_name: 'mimocode',
            kind: 'run_completed',
            title: 'Run completed',
            summary: 'MiMoCode finished the current turn',
        });

        expect(localizedTipSummary(t, tip)).toBe('MiMoCode 完成了当前轮次');
    });
});
