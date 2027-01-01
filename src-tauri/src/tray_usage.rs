use crate::account_usage::{AccountUsageMetric, AccountUsageProviderState, AccountUsageSnapshot};
#[cfg(target_os = "macos")]
const PROVIDER_ATTACHMENT_SIZE: f64 = 16.0;
#[cfg(target_os = "macos")]
const PROVIDER_ATTACHMENT_Y_OFFSET: f64 = -3.4;

/// 菜单栏额度百分比显示模式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuBarQuotaMode {
    Used,
    Remaining,
}

impl MenuBarQuotaMode {
    fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("remaining") => Self::Remaining,
            _ => Self::Used,
        }
    }
}

/// 将设置值规范为 used / remaining，缺省或非法值回退到已用
pub(crate) fn normalize_menu_bar_quota_mode(value: Option<&str>) -> String {
    match MenuBarQuotaMode::from_setting(value) {
        MenuBarQuotaMode::Remaining => "remaining".to_string(),
        MenuBarQuotaMode::Used => "used".to_string(),
    }
}

fn menu_bar_quota_mode(conn: &rusqlite::Connection) -> MenuBarQuotaMode {
    let value = crate::db::queries::get_setting(conn, "menu_bar_quota_mode")
        .ok()
        .flatten();
    MenuBarQuotaMode::from_setting(value.as_deref())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuBarUsageItem {
    provider_id: String,
    usage_title: String,
}

impl MenuBarUsageItem {
    pub(crate) fn usage_title(&self) -> &str {
        &self.usage_title
    }
}

pub(crate) fn account_usage_menu_bar_items(conn: &rusqlite::Connection) -> Vec<MenuBarUsageItem> {
    let states = match crate::account_usage::store::list_provider_states(conn) {
        Ok(states) => states,
        Err(_) => return Vec::new(),
    };
    let snapshots = crate::account_usage::store::latest_snapshots(conn).unwrap_or_default();
    build_account_usage_menu_bar_items(&states, &snapshots, menu_bar_quota_mode(conn))
}

#[cfg(test)]
pub(crate) fn build_account_usage_percentage_suffix(
    states: &[AccountUsageProviderState],
    snapshots: &[AccountUsageSnapshot],
) -> Option<String> {
    build_account_usage_percentage_suffix_with_mode(states, snapshots, MenuBarQuotaMode::Used)
}

#[cfg(test)]
pub(crate) fn build_account_usage_percentage_suffix_with_mode(
    states: &[AccountUsageProviderState],
    snapshots: &[AccountUsageSnapshot],
    mode: MenuBarQuotaMode,
) -> Option<String> {
    let items = build_account_usage_menu_bar_items(states, snapshots, mode);
    if items.is_empty() {
        None
    } else {
        Some(
            items
                .iter()
                .map(|item| item.usage_title())
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

pub(crate) fn build_account_usage_menu_bar_items(
    states: &[AccountUsageProviderState],
    snapshots: &[AccountUsageSnapshot],
    mode: MenuBarQuotaMode,
) -> Vec<MenuBarUsageItem> {
    states
        .iter()
        .filter(|state| state.enabled && state.show_in_menu_bar)
        .filter(|state| provider_icon_available(&state.provider_id))
        .map(|state| MenuBarUsageItem {
            provider_id: state.provider_id.clone(),
            usage_title: provider_usage_title(&state.provider_id, snapshots, mode),
        })
        .collect()
}

fn provider_icon_available(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "codex" | "claude-code" | "cursor" | "github-copilot" | "mimocode" | "opencode-go"
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn set_main_tray_usage_title(
    tray: &tauri::tray::TrayIcon,
    token_title: String,
    items: Vec<MenuBarUsageItem>,
) -> tauri::Result<()> {
    let (plain_title, markers) = build_title_with_icon_markers(&token_title, &items);

    tray.with_inner_tray_icon(move |inner| {
        use objc2::{AnyThread, MainThreadMarker};
        use objc2_foundation::NSString;
        use objc2_foundation::{NSMutableAttributedString, NSRange};

        let Some(status_item) = inner.ns_status_item() else {
            return;
        };
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(button) = status_item.button(mtm) else {
            return;
        };

        button.setTitle(&NSString::from_str(&plain_title));
        let attributed_title = button.attributedTitle();
        let title_color = attributed_title_color(&attributed_title);
        let mutable_title = NSMutableAttributedString::initWithAttributedString(
            NSMutableAttributedString::alloc(),
            &attributed_title,
        );

        for (location, provider_id) in markers.into_iter().rev() {
            if let Some(attachment) =
                provider_attachment_attributed_string(&provider_id, &title_color)
            {
                mutable_title.replaceCharactersInRange_withAttributedString(
                    NSRange::new(location, 1),
                    &attachment,
                );
            }
        }

        button.setAttributedTitle(&mutable_title);

        // 同步 Tauri 覆盖在 status item 上的事件层尺寸，避免标题宽度变化后点击区域滞后。
        let frame = button.frame();
        for view in button.subviews().iter() {
            view.setFrame(frame);
        }
    })
}

#[cfg(target_os = "macos")]
/**
 * 根据提供商和标题颜色生成菜单栏图标附件，图标不可用时返回 None
 */
fn provider_attachment_attributed_string(
    provider_id: &str,
    color: &objc2_app_kit::NSColor,
) -> Option<objc2::rc::Retained<objc2_foundation::NSAttributedString>> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSAttributedStringAttachmentConveniences, NSImage, NSTextAttachment};
    use objc2_foundation::{NSAttributedString, NSData, NSPoint, NSRect, NSSize};

    let data = NSData::with_bytes(provider_icon_bytes(provider_id)?);
    let image = NSImage::initWithData(NSImage::alloc(), &data)?;
    // Cursor 的实心图形需要更小的尺寸来平衡视觉重量，缩小后保持原有中心位置
    let icon_size = if provider_id == "cursor" {
        13.0
    } else {
        PROVIDER_ATTACHMENT_SIZE
    };
    let y_offset = PROVIDER_ATTACHMENT_Y_OFFSET + (PROVIDER_ATTACHMENT_SIZE - icon_size) / 2.0;
    let image = tinted_provider_icon(&image, color, icon_size);

    let attachment = NSTextAttachment::new();
    attachment.setImage(Some(&image));
    attachment.setBounds(NSRect::new(
        NSPoint::new(0.0, y_offset),
        NSSize::new(icon_size, icon_size),
    ));

    Some(NSAttributedString::attributedStringWithAttachment(
        &attachment,
    ))
}

#[cfg(target_os = "macos")]
fn attributed_title_color(
    title: &objc2_foundation::NSAttributedString,
) -> objc2::rc::Retained<objc2_app_kit::NSColor> {
    use core::ptr;

    use objc2_app_kit::{NSColor, NSForegroundColorAttributeName};

    unsafe {
        title
            .attribute_atIndex_effectiveRange(NSForegroundColorAttributeName, 0, ptr::null_mut())
            .and_then(|value| value.downcast::<NSColor>().ok())
            .unwrap_or_else(NSColor::labelColor)
    }
}

#[cfg(target_os = "macos")]
/**
 * 将源图标按指定颜色和边长绘制，返回用于菜单栏的图像
 */
fn tinted_provider_icon(
    source: &objc2_app_kit::NSImage,
    color: &objc2_app_kit::NSColor,
    icon_size: f64,
) -> objc2::rc::Retained<objc2_app_kit::NSImage> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSCompositingOperation, NSImage, NSRectFillUsingOperation};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let size = NSSize::new(icon_size, icon_size);
    let rect = NSRect::new(NSPoint::ZERO, size);
    let image = NSImage::initWithSize(NSImage::alloc(), size);

    #[allow(deprecated)]
    {
        image.lockFocus();
        source.drawInRect_fromRect_operation_fraction(
            rect,
            NSRect::ZERO,
            NSCompositingOperation::SourceOver,
            1.0,
        );
        color.setFill();
        NSRectFillUsingOperation(rect, NSCompositingOperation::SourceIn);
        image.unlockFocus();
    }
    image.setTemplate(false);

    image
}

#[cfg(target_os = "macos")]
fn build_title_with_icon_markers(
    token_title: &str,
    items: &[MenuBarUsageItem],
) -> (String, Vec<(usize, String)>) {
    let mut title = token_title.to_string();
    let mut utf16_len = title.encode_utf16().count();
    let mut markers = Vec::with_capacity(items.len());

    for item in items {
        title.push(' ');
        utf16_len += 1;
        markers.push((utf16_len, item.provider_id.clone()));
        title.push('\u{fffc}');
        utf16_len += 1;
        title.push(' ');
        utf16_len += 1;
        title.push_str(&item.usage_title);
        utf16_len += item.usage_title.encode_utf16().count();
    }

    (title, markers)
}

#[cfg(target_os = "macos")]
fn provider_icon_bytes(provider_id: &str) -> Option<&'static [u8]> {
    match provider_id {
        "codex" => Some(include_bytes!("../icons/provider-menubar/codex.pdf")),
        "claude-code" => Some(include_bytes!("../icons/provider-menubar/claude-code.pdf")),
        // 菜单栏沿用 PDF，避免依赖旧版 macOS 对 SVG 和 em 尺寸的解析
        "cursor" => Some(include_bytes!("../icons/provider-menubar/cursor.pdf")),
        "github-copilot" => Some(include_bytes!(
            "../icons/provider-menubar/github-copilot.pdf"
        )),
        "mimocode" => Some(include_bytes!("../icons/provider-menubar/xiaomimimo.pdf")),
        "opencode-go" => Some(include_bytes!(
            "../../src/assets/provider-icons/opencode.svg"
        )),
        _ => None,
    }
}

fn provider_usage_title(
    provider_id: &str,
    snapshots: &[AccountUsageSnapshot],
    mode: MenuBarQuotaMode,
) -> String {
    best_provider_percentage(provider_id, snapshots)
        .map(|used| {
            let percentage = match mode {
                MenuBarQuotaMode::Used => used,
                // 剩余模式展示最受限窗口：100% 减去最高已用百分比
                MenuBarQuotaMode::Remaining => (100.0 - used).clamp(0.0, 100.0),
            };
            format!("{:.0}%", percentage.round())
        })
        .unwrap_or_else(|| "--%".to_string())
}

fn best_provider_percentage(provider_id: &str, snapshots: &[AccountUsageSnapshot]) -> Option<f64> {
    snapshots
        .iter()
        .filter(|snapshot| snapshot.provider_id == provider_id)
        // Cursor 授权失效后卡片与菜单栏均停止展示旧额度，普通网络失败仍保留缓存
        .filter(|snapshot| {
            provider_id != "cursor"
                || !matches!(
                    snapshot
                        .error
                        .as_ref()
                        .map(|error| &error.code)
                        .unwrap_or(&snapshot.status),
                    crate::account_usage::AccountUsageStatus::AuthRequired
                        | crate::account_usage::AccountUsageStatus::CredentialUnavailable
                )
        })
        .flat_map(|snapshot| snapshot.metrics.iter())
        .filter_map(metric_percentage)
        .max_by(|a, b| a.total_cmp(b))
}

fn metric_percentage(metric: &AccountUsageMetric) -> Option<f64> {
    let percentage = metric
        .percentage
        .or_else(|| match (metric.used, metric.limit) {
            (Some(used), Some(limit)) if limit > 0.0 => Some(used / limit * 100.0),
            _ => None,
        })?;
    if percentage.is_finite() {
        Some(percentage.clamp(0.0, 100.0))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_usage::{
        AccountUsageConfidence, AccountUsageMetricScope, AccountUsageSource, AccountUsageStatus,
    };

    /**
     * 共享池明细不参与额度汇总，授权失效时不继续展示缓存百分比
     */
    #[test]
    fn cursor_tray_ignores_product_share_and_expired_quota() {
        let mut snapshot: AccountUsageSnapshot = serde_json::from_value(serde_json::json!({
            "provider_id":"cursor", "account_key":"test", "status":"ok",
            "source":"internal_api", "confidence":"medium", "stale":false,
            "observed_at":"2026-11-24T00:00:00Z", "metrics":[
                {"metric_key":"cursor.shared", "label":"Shared", "unit":"percent", "scope":"account", "percentage":42},
                {"metric_key":"cursor.product.grok_bot", "label":"Grok Bot", "unit":"percent_share", "scope":"account", "used":90}
            ]
        })).unwrap();
        assert_eq!(
            provider_usage_title("cursor", &[snapshot.clone()], MenuBarQuotaMode::Used),
            "42%"
        );
        snapshot.status = AccountUsageStatus::Stale;
        snapshot.error = Some(crate::account_usage::AccountUsageError::new(
            AccountUsageStatus::AuthRequired,
            "重新授权",
        ));
        assert_eq!(
            provider_usage_title("cursor", &[snapshot.clone()], MenuBarQuotaMode::Used),
            "--%"
        );
        assert_eq!(
            provider_usage_title("cursor", &[snapshot], MenuBarQuotaMode::Remaining),
            "--%"
        );
    }

    #[test]
    fn test_provider_usage_title_uses_highest_percentage() {
        let snapshots = vec![AccountUsageSnapshot {
            provider_id: "codex".to_string(),
            account_key: "default".to_string(),
            account_label: None,
            plan: None,
            status: AccountUsageStatus::Ok,
            source: AccountUsageSource::AuthFile,
            confidence: AccountUsageConfidence::High,
            observed_at: "2026-05-16T00:00:00Z".to_string(),
            period_start: None,
            period_end: None,
            reset_at: None,
            stale: false,
            error: None,
            metrics: vec![
                AccountUsageMetric {
                    metric_key: "codex.primary".to_string(),
                    label: "5h".to_string(),
                    unit: "percent".to_string(),
                    scope: AccountUsageMetricScope::Workspace,
                    used: Some(20.0),
                    limit: Some(100.0),
                    remaining: Some(80.0),
                    percentage: Some(20.0),
                    reset_at: None,
                },
                AccountUsageMetric {
                    metric_key: "codex.secondary".to_string(),
                    label: "7d".to_string(),
                    unit: "percent".to_string(),
                    scope: AccountUsageMetricScope::Workspace,
                    used: Some(42.0),
                    limit: Some(100.0),
                    remaining: Some(58.0),
                    percentage: Some(42.0),
                    reset_at: None,
                },
            ],
        }];

        assert_eq!(
            provider_usage_title("codex", &snapshots, MenuBarQuotaMode::Used),
            "42%"
        );
        // 5h 已用 20%、7d 已用 42% 时，剩余模式展示最受限窗口的 58%
        assert_eq!(
            provider_usage_title("codex", &snapshots, MenuBarQuotaMode::Remaining),
            "58%"
        );
    }

    #[test]
    fn test_provider_usage_title_clamps_rounds_and_falls_back() {
        let make_snapshot = |percentage: Option<f64>| AccountUsageSnapshot {
            provider_id: "codex".to_string(),
            account_key: "default".to_string(),
            account_label: None,
            plan: None,
            status: AccountUsageStatus::Ok,
            source: AccountUsageSource::AuthFile,
            confidence: AccountUsageConfidence::High,
            observed_at: "2026-05-16T00:00:00Z".to_string(),
            period_start: None,
            period_end: None,
            reset_at: None,
            stale: false,
            error: None,
            metrics: vec![AccountUsageMetric {
                metric_key: "codex.primary".to_string(),
                label: "5h".to_string(),
                unit: "percent".to_string(),
                scope: AccountUsageMetricScope::Workspace,
                used: None,
                limit: None,
                remaining: None,
                percentage,
                reset_at: None,
            }],
        };

        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(42.4))],
                MenuBarQuotaMode::Used
            ),
            "42%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(42.4))],
                MenuBarQuotaMode::Remaining
            ),
            "58%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(140.0))],
                MenuBarQuotaMode::Used
            ),
            "100%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(140.0))],
                MenuBarQuotaMode::Remaining
            ),
            "0%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(-8.0))],
                MenuBarQuotaMode::Used
            ),
            "0%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(-8.0))],
                MenuBarQuotaMode::Remaining
            ),
            "100%"
        );
        assert_eq!(
            provider_usage_title("codex", &[make_snapshot(None)], MenuBarQuotaMode::Used),
            "--%"
        );
        assert_eq!(
            provider_usage_title(
                "codex",
                &[make_snapshot(Some(f64::NAN))],
                MenuBarQuotaMode::Remaining
            ),
            "--%"
        );
        assert_eq!(
            provider_usage_title("codex", &[], MenuBarQuotaMode::Remaining),
            "--%"
        );
    }

    #[test]
    fn test_menu_bar_quota_mode_defaults_to_used() {
        assert_eq!(normalize_menu_bar_quota_mode(None), "used");
        assert_eq!(normalize_menu_bar_quota_mode(Some("used")), "used");
        assert_eq!(
            normalize_menu_bar_quota_mode(Some("remaining")),
            "remaining"
        );
        assert_eq!(normalize_menu_bar_quota_mode(Some("invalid")), "used");
        assert_eq!(MenuBarQuotaMode::from_setting(None), MenuBarQuotaMode::Used);
    }

    #[test]
    fn test_account_usage_menu_bar_items_reads_quota_mode_setting() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA_SQL).unwrap();
        crate::account_usage::store::init_schema(&conn).unwrap();
        crate::account_usage::store::ensure_provider_state(&conn, "codex", 300).unwrap();
        crate::account_usage::store::upsert_provider_state(
            &conn,
            &AccountUsageProviderState {
                provider_id: "codex".to_string(),
                enabled: true,
                show_in_menu_bar: true,
                refresh_interval_secs: 300,
                last_refresh_at: None,
                retry_after_until: None,
                credential_ref: None,
                credential_label: None,
                auto_discovery_enabled: false,
            },
        )
        .unwrap();
        crate::account_usage::store::upsert_snapshot(
            &conn,
            &AccountUsageSnapshot {
                provider_id: "codex".to_string(),
                account_key: "default".to_string(),
                account_label: None,
                plan: None,
                status: AccountUsageStatus::Ok,
                source: AccountUsageSource::AuthFile,
                confidence: AccountUsageConfidence::High,
                observed_at: "2026-05-16T00:00:00Z".to_string(),
                period_start: None,
                period_end: None,
                reset_at: None,
                stale: false,
                error: None,
                metrics: vec![AccountUsageMetric {
                    metric_key: "codex.primary".to_string(),
                    label: "5h".to_string(),
                    unit: "percent".to_string(),
                    scope: AccountUsageMetricScope::Workspace,
                    used: Some(20.0),
                    limit: Some(100.0),
                    remaining: Some(80.0),
                    percentage: Some(20.0),
                    reset_at: None,
                }],
            },
        )
        .unwrap();

        let used_items = account_usage_menu_bar_items(&conn);
        assert_eq!(used_items[0].usage_title(), "20%");

        crate::db::queries::set_setting(&conn, "menu_bar_quota_mode", "remaining").unwrap();
        let remaining_items = account_usage_menu_bar_items(&conn);
        assert_eq!(remaining_items[0].usage_title(), "80%");
    }

    #[test]
    fn test_build_account_usage_percentage_suffix() {
        let states = vec![
            AccountUsageProviderState {
                provider_id: "codex".to_string(),
                enabled: true,
                show_in_menu_bar: true,
                refresh_interval_secs: 300,
                last_refresh_at: None,
                retry_after_until: None,
                credential_ref: None,
                credential_label: None,
                auto_discovery_enabled: false,
            },
            AccountUsageProviderState {
                provider_id: "cursor".to_string(),
                enabled: false,
                show_in_menu_bar: true,
                refresh_interval_secs: 600,
                last_refresh_at: None,
                retry_after_until: None,
                credential_ref: None,
                credential_label: None,
                auto_discovery_enabled: false,
            },
        ];
        let snapshots = vec![AccountUsageSnapshot {
            provider_id: "codex".to_string(),
            account_key: "default".to_string(),
            account_label: None,
            plan: None,
            status: AccountUsageStatus::Ok,
            source: AccountUsageSource::AuthFile,
            confidence: AccountUsageConfidence::High,
            observed_at: "2026-05-16T00:00:00Z".to_string(),
            period_start: None,
            period_end: None,
            reset_at: None,
            stale: false,
            error: None,
            metrics: vec![AccountUsageMetric {
                metric_key: "codex.primary".to_string(),
                label: "5h".to_string(),
                unit: "percent".to_string(),
                scope: AccountUsageMetricScope::Workspace,
                used: Some(35.0),
                limit: Some(100.0),
                remaining: Some(65.0),
                percentage: Some(35.0),
                reset_at: None,
            }],
        }];

        assert_eq!(
            build_account_usage_percentage_suffix(&states, &snapshots),
            Some("35%".to_string())
        );
        assert_eq!(
            build_account_usage_percentage_suffix_with_mode(
                &states,
                &snapshots,
                MenuBarQuotaMode::Remaining
            ),
            Some("65%".to_string())
        );
    }

    #[test]
    fn test_build_account_usage_percentage_suffix_filters_unknown_provider() {
        let states = vec![AccountUsageProviderState {
            provider_id: "unknown".to_string(),
            enabled: true,
            show_in_menu_bar: true,
            refresh_interval_secs: 300,
            last_refresh_at: None,
            retry_after_until: None,
            credential_ref: None,
            credential_label: None,
            auto_discovery_enabled: false,
        }];

        assert_eq!(build_account_usage_percentage_suffix(&states, &[]), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_build_title_with_icon_markers_places_icon_after_token_title() {
        let items = vec![MenuBarUsageItem {
            provider_id: "codex".to_string(),
            usage_title: "18%".to_string(),
        }];
        let (title, markers) = build_title_with_icon_markers("19.7M", &items);

        assert_eq!(title, "19.7M \u{fffc} 18%");
        assert_eq!(markers, vec![(6, "codex".to_string())]);
    }
}
