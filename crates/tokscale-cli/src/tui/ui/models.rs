use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use super::click_areas;
use super::widgets::{
    fit_workspace_label_to_width, format_cost, format_cost_per_million, format_ms_per_1k,
    format_tokens, get_client_display_name, get_provider_display_name, total_tokens_cell,
    truncate_text, truncate_to_width, viewport_scrollbar_state,
};
use crate::tui::app::{App, SortDirection, SortField};
use crate::tui::i18n::{tr, MessageKey, TuiLanguage};
use crate::tui::settings::CacheMetric;
use tokscale_core::GroupBy;

const WORKSPACE_COLUMN_BASE_WIDTH: u16 = 18;

/// Width the Workspace column gets once the row has surplus to spend.
///
/// Enough for `repo ⑃ worktree` on a maximized terminal, which is the case the
/// truncated-label bug was actually reported from.
const WORKSPACE_COLUMN_WIDE_WIDTH: u16 = 44;

/// Declaration order is display order, independent of admission priority.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Column {
    Rank,
    Workspace,
    Machine,
    Model,
    Provider,
    Source,
    Input,
    Output,
    CacheRead,
    CacheWrite,
    CacheMetric,
    Tokens,
    Total,
    MsPer1k,
    Cost,
    CostPer1M,
}

impl Column {
    fn label(self, lang: TuiLanguage, metric: CacheMetric) -> &'static str {
        use Column::*;
        let key = match self {
            Rank => MessageKey::ColRank,
            Workspace => MessageKey::ColWorkspace,
            Machine => MessageKey::ColMachine,
            Model => MessageKey::ColModel,
            Provider => MessageKey::ColProvider,
            Source => MessageKey::ColSource,
            Input => MessageKey::ColInput,
            Output => MessageKey::ColOutput,
            CacheRead => MessageKey::ColCacheRead,
            CacheWrite => MessageKey::ColCacheWrite,
            CacheMetric => return metric.label(lang),
            Tokens => MessageKey::ColTokens,
            Total => MessageKey::ColTotal,
            MsPer1k => MessageKey::ColMsPer1k,
            Cost => MessageKey::ColCost,
            CostPer1M => MessageKey::ColCostPer1M,
        };
        tr(lang, key)
    }

    fn sort_field(self) -> Option<SortField> {
        match self {
            Self::Total | Self::Tokens => Some(SortField::Tokens),
            Self::Cost => Some(SortField::Cost),
            _ => None,
        }
    }
}

fn wide_columns(group_by: &GroupBy, inner: u16) -> Vec<(Column, u16)> {
    use Column::*;
    let mut columns = vec![(Rank, 3), (Total, 10), (Cost, 10)];
    let label = match group_by {
        GroupBy::WorkspaceModel => Some(Workspace),
        GroupBy::MachineModel => Some(Machine),
        _ => None,
    };
    let grouped = label.is_some();

    // Reserve Model and the grouping label before adding optional metrics.
    let model_min = 20;
    let label_cost = if grouped {
        WORKSPACE_COLUMN_BASE_WIDTH + 1
    } else {
        0
    };
    // Each additional column also needs a one-cell separator. Stop at the
    // first group that doesn't fit so widening never removes a visible column.
    let used = model_min + label_cost + columns.iter().map(|(_, width)| width + 1).sum::<u16>();
    let mut remaining = inner.saturating_sub(used);
    let cache = if grouped { 12 } else { 10 };
    let groups: &[&[(Column, u16)]] = &[
        &[(CostPer1M, 10)],
        &[(Source, 14)],
        &[(Input, 10), (Output, 10)],
        &[(Provider, if grouped { 16 } else { 18 })],
        &[(CacheRead, cache), (CacheWrite, cache)],
        if grouped { &[] } else { &[(CacheMetric, 8)] },
        &[(MsPer1k, 10)],
    ];
    for group in groups {
        let needed = group.iter().map(|(_, width)| width + 1).sum::<u16>();
        if needed > remaining {
            break;
        }
        columns.extend_from_slice(group);
        remaining -= needed;
    }
    if let Some(label) = label {
        let extra = WORKSPACE_COLUMN_WIDE_WIDTH - WORKSPACE_COLUMN_BASE_WIDTH;
        if remaining >= extra {
            columns.push((label, WORKSPACE_COLUMN_WIDE_WIDTH));
            remaining -= extra;
        } else {
            columns.push((label, WORKSPACE_COLUMN_BASE_WIDTH));
        }
    }
    columns.push((Model, model_min + remaining));
    columns.sort_by_key(|&(column, _)| column);
    columns
}

fn workspace_label(model: &crate::tui::data::ModelUsage) -> &str {
    model
        .workspace_label
        .as_deref()
        .unwrap_or("Unknown workspace")
}

fn machine_label(model: &crate::tui::data::ModelUsage) -> &str {
    model
        .machine
        .as_deref()
        .unwrap_or(tokscale_core::machine_label::DEFAULT_LOCAL_MACHINE_LABEL)
}

pub(super) fn model_display_name(
    model: &crate::tui::data::ModelUsage,
    group_by: &GroupBy,
) -> String {
    match group_by {
        GroupBy::WorkspaceModel => format!("{} / {}", workspace_label(model), model.model),
        GroupBy::MachineModel => format!("{} / {}", machine_label(model), model.model),
        _ => model.model.clone(),
    }
}

pub fn render(frame: &mut Frame, app: &mut App, area: Rect) {
    if app.is_model_trend_active() {
        super::model_trend::render(frame, app, area);
        return;
    }

    let lang = app.settings.tui_language;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .title(Span::styled(
            format!(" {} ", tr(lang, MessageKey::TabModels)),
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible_height = inner.height.saturating_sub(1) as usize;
    app.set_max_visible_items(visible_height);

    let is_narrow = app.is_narrow();
    let is_very_narrow = app.is_very_narrow();
    let sort_field = app.sort_field;
    let sort_direction = app.sort_direction;
    let scroll_offset = app.scroll_offset;
    let selected_index = app.selected_index;
    let group_by = app.group_by.borrow().clone();
    let theme_accent = app.theme.accent;
    let theme_muted = app.theme.muted;
    let selection_style = app.theme.selection_style();
    let metric_input_style = app.theme.metric_input_style();
    let metric_output_style = app.theme.metric_output_style();
    let metric_cache_read_style = app.theme.metric_cache_read_style();
    let metric_cache_write_style = app.theme.metric_cache_write_style();
    let striped_row_style = app.theme.striped_row_style();

    let models = app.get_sorted_models();
    if models.is_empty() {
        let empty_msg = Paragraph::new(tr(lang, MessageKey::EmptyNoUsageData))
            .style(Style::default().fg(theme_muted))
            .alignment(Alignment::Center);
        frame.render_widget(empty_msg, inner);
        return;
    }

    use Column::*;
    let columns = if is_very_narrow {
        vec![(Model, 70), (Cost, 30)]
    } else if is_narrow {
        vec![(Model, 50), (Tokens, 25), (Cost, 25)]
    } else {
        wide_columns(&group_by, inner.width)
    };
    let widths: Vec<_> = columns
        .iter()
        .map(|&(_, width)| {
            if is_narrow {
                Constraint::Percentage(width)
            } else {
                Constraint::Length(width)
            }
        })
        .collect();

    let sort_indicator = |field: SortField| -> &'static str {
        if sort_field == field {
            match sort_direction {
                SortDirection::Ascending => app.glyphs.sort_up,
                SortDirection::Descending => app.glyphs.sort_down,
            }
        } else {
            ""
        }
    };

    let sort_column = |i: usize| columns[i].0.sort_field();
    let header = Row::new(columns.iter().map(|&(column, _)| {
        let label = column.label(lang, app.settings.cache_metric);
        let indicator = column.sort_field().map_or("", sort_indicator);
        Cell::from(format!("{label}{indicator}"))
    }))
    .style(
        Style::default()
            .fg(theme_accent)
            .add_modifier(Modifier::BOLD),
    )
    .height(1);

    let models_len = models.len();
    let start = scroll_offset.min(models_len.saturating_sub(1));
    let end = (start + visible_height).min(models_len);

    if start >= models_len {
        return;
    }

    let rows: Vec<Row> = models[start..end]
        .iter()
        .enumerate()
        .map(|(i, model)| {
            let idx = i + start;
            let is_selected = idx == selected_index;
            let is_striped = idx % 2 == 1;

            let model_color = app.model_color_for(&model.provider, &model.color_key);
            let cells =
                columns.iter().map(|&(column, width)| {
                    let width = width as usize;
                    match column {
                        Rank => Cell::from((idx + 1).to_string())
                            .style(Style::default().fg(theme_muted)),
                        Workspace | Machine => {
                            let label = if column == Machine {
                                truncate_to_width(machine_label(model), width)
                            } else {
                                fit_workspace_label_to_width(workspace_label(model), width)
                            };
                            Cell::from(label).style(
                                Style::default()
                                    .fg(theme_accent)
                                    .add_modifier(Modifier::BOLD),
                            )
                        }
                        Model if is_narrow => Cell::from(truncate_text(
                            &model_display_name(model, &group_by),
                            if is_very_narrow { 15 } else { 25 },
                        ))
                        .style(Style::default().fg(model_color)),
                        Model => Cell::from(truncate_to_width(&model.model, width)).style(
                            Style::default()
                                .fg(model_color)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Provider => Cell::from(get_provider_display_name(&model.provider)),
                        Source => Cell::from(get_client_display_name(&model.client))
                            .style(Style::default().fg(theme_muted)),
                        Input => {
                            Cell::from(format_tokens(model.tokens.input)).style(metric_input_style)
                        }
                        Output => Cell::from(format_tokens(model.tokens.output))
                            .style(metric_output_style),
                        CacheRead => Cell::from(format_tokens(model.tokens.cache_read))
                            .style(metric_cache_read_style),
                        CacheWrite => Cell::from(format_tokens(model.tokens.cache_write))
                            .style(metric_cache_write_style),
                        CacheMetric => Cell::from(app.settings.cache_metric.format_for_width(
                            &model.tokens,
                            app.glyphs,
                            width,
                        ))
                        .style(app.theme.count_style()),
                        Tokens | Total => total_tokens_cell(model.tokens.total(), &app.theme),
                        MsPer1k => Cell::from(format_ms_per_1k(
                            model.performance.ms_per_1k_tokens,
                            app.glyphs,
                        ))
                        .style(app.theme.hint_key_style()),
                        Cost => Cell::from(format_cost(model.cost))
                            .style(Style::default().fg(Color::Green)),
                        CostPer1M => Cell::from(format_cost_per_million(
                            model.cost,
                            model.tokens.total(),
                            app.glyphs,
                        ))
                        .style(Style::default().fg(Color::Rgb(150, 200, 150))),
                    }
                });

            let row_style = if is_selected {
                selection_style
            } else if is_striped {
                striped_row_style
            } else {
                Style::default()
            };

            Row::new(cells).style(row_style).height(1)
        })
        .collect();

    let table = Table::new(rows, widths.iter().copied())
        .header(header)
        .row_highlight_style(selection_style);

    frame.render_widget(table, inner);
    app.click_areas
        .extend(click_areas::sort_headers(inner, &widths, sort_column));
    app.click_areas.extend(click_areas::rows(inner, start..end));

    if models_len > visible_height {
        let scrollbar = app.glyphs.scrollbar();

        let mut scrollbar_state =
            viewport_scrollbar_state(models_len, scroll_offset, visible_height);

        let scrollbar_area = area.inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
        app.click_areas
            .extend(click_areas::scrollbar(scrollbar_area));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::ui::header_budget::{assert_header_layout_fits, assert_headers_render_in_full};

    // Full grouped layout, including separators and a 44-cell label.
    const WORKSPACE_SURPLUS_MIN_WIDTH: u16 = 193;

    fn workspace_column_width(inner: u16) -> u16 {
        wide_columns(&GroupBy::WorkspaceModel, inner)
            .into_iter()
            .find(|(column, _)| *column == Column::Workspace)
            .unwrap()
            .1
    }

    #[test]
    fn workspace_layout_never_starves_its_neighbors() {
        for inner in 78..=400 {
            let columns = wide_columns(&GroupBy::WorkspaceModel, inner);
            let used = columns.iter().map(|(_, width)| width + 1).sum::<u16>() - 1;
            assert_eq!(used, inner);
            for (column, width) in columns {
                match column {
                    Column::Model => assert!(width >= 20),
                    Column::Cost | Column::CostPer1M | Column::Total => assert_eq!(width, 10),
                    _ => {}
                }
            }
        }
    }

    /// The column has to actually get wider somewhere, or the fix does nothing.
    #[test]
    fn workspace_column_widens_once_the_row_has_surplus() {
        assert_eq!(
            workspace_column_width(WORKSPACE_SURPLUS_MIN_WIDTH - 1),
            WORKSPACE_COLUMN_BASE_WIDTH
        );
        assert_eq!(
            workspace_column_width(WORKSPACE_SURPLUS_MIN_WIDTH),
            WORKSPACE_COLUMN_WIDE_WIDTH
        );
        // `repo ⑃ worktree` for the reported case fits at the wide size.
        assert!(
            WORKSPACE_COLUMN_WIDE_WIDTH as usize
                >= "ea-world-service ⑃ nicole-25-20".chars().count()
        );
    }

    /// Labels drawn from the shapes the aggregator actually produces: sibling
    /// worktrees whose names differ only in their last characters, six worktrees
    /// of one repo, and parent-qualified repo names.
    fn colliding_label_fixture() -> Vec<String> {
        let mut labels = vec![
            "tokscale-2 ⑃ wf_2429b20d-2d5-1".to_string(),
            "tokscale-2 ⑃ wf_2429b20d-2d5-10".to_string(),
            "tokscale-2 ⑃ wf_aacbce6c-c09-1".to_string(),
            "tokscale-2 ⑃ wf_aacbce6c-c09-2".to_string(),
            "junhoyeo/tokscale ⑃ pr1105-dedupe-p1".to_string(),
            "junhoyeo/tokscale ⑃ pr1105-dedupe-p1-target".to_string(),
            "swebench-matplotlib__matplotlib-25775-dven5vd8/matplotlib".to_string(),
            "swebench-matplotlib__matplotlib-25775-8hddztzg/matplotlib".to_string(),
            "swebench-matplotlib__matplotlib-24870-_z_ymmel/matplotlib".to_string(),
        ];
        labels.extend((1..=6).map(|n| format!("tokscale ⑃ worker-{n}")));
        labels
    }

    /// The regression this fixes: the labels are unique STRINGS, but the row the
    /// user sees is the truncated label, and a head-first cut rendered distinct
    /// worktrees identically at the width the column is granted on an ordinary
    /// terminal. Asserted at 18, 44 and 60 cells — the base column width, the
    /// wide width, and a width in between — against the same head cut the column
    /// used before, so the test fails if the elision is reverted.
    #[test]
    fn workspace_cells_render_distinctly_at_the_widths_the_column_gets() {
        let labels = colliding_label_fixture();
        for cells in [18usize, 44, 60] {
            let rendered: std::collections::HashSet<String> = labels
                .iter()
                .map(|label| fit_workspace_label_to_width(label, cells))
                .collect();
            assert_eq!(
                rendered.len(),
                labels.len(),
                "{cells}-cell rows collapsed onto each other: {rendered:?}"
            );
        }

        // 18 and 44 are widths the layout really hands this column out, so the
        // sizes above are ones a terminal produces rather than ones picked to
        // make the numbers look good. 60 is measured too, as headroom for a
        // future wider column.
        for cells in [18u16, 44] {
            assert!(
                (78u16..=400).any(|total| workspace_column_width(total) == cells),
                "no terminal width grants the Workspace column {cells} cells"
            );
        }

        // The old head cut is what produced the collisions.
        let head: std::collections::HashSet<String> = labels
            .iter()
            .map(|label| truncate_to_width(label, 18))
            .collect();
        assert!(
            head.len() < labels.len(),
            "fixture no longer reproduces the head-cut collision: {head:?}"
        );
    }

    /// Pins the painted screen, not the helpers behind it. The reported symptom
    /// was purely visual -- readable labels that still rendered as a truncated
    /// shared prefix -- so only the rendered buffer can prove it is fixed.
    #[test]
    fn workspace_grouping_paints_full_repo_and_worktree_labels() {
        use crate::tui::app::{Tab, TuiConfig};
        use crate::tui::data::ModelUsage;
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = App::new_with_cached_data(
            TuiConfig {
                theme: "blue".to_string(),
                refresh: 0,
                sessions_path: None,
                clients: None,
                since: None,
                until: None,
                year: None,
                initial_tab: None,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        app.settings.tui_language = crate::tui::i18n::TuiLanguage::En;

        let width = 200u16;
        app.terminal_width = width;
        app.current_tab = Tab::Models;
        *app.group_by.borrow_mut() = GroupBy::WorkspaceModel;
        app.data.models = vec![ModelUsage {
            model: "claude-opus-5".to_string(),
            color_key: "claude-opus-5".to_string(),
            provider: "anthropic".to_string(),
            client: "claude".to_string(),
            workspace_key: Some("/Users/z/devpro/ea/ea-world-service".to_string()),
            // The label the aggregator now produces for a worktree row.
            workspace_label: Some("ea-world-service ⑃ nicole-25-20".to_string()),
            machine: None,
            tokens: Default::default(),
            cost: 5367.48,
            performance: Default::default(),
            session_count: 1,
            group_key: String::new(),
            daily: Vec::new(),
        }];

        let backend = TestBackend::new(width, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, Rect::new(0, 0, width, 8)))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("ea-world-service ⑃ nicole-25-20"),
            "workspace label must be painted in full, got:\n{screen}"
        );
        // The old behavior: a right-truncated label ending in an ellipsis.
        assert!(
            !screen.contains("ea-world-s…") && !screen.contains("ea-world-s..."),
            "label must not be truncated at this width, got:\n{screen}"
        );
    }

    fn make_table_app(width: u16, group_by: GroupBy) -> App {
        use crate::tui::app::{Tab, TuiConfig};
        use crate::tui::data::ModelUsage;

        let mut app = App::new_with_cached_data(
            TuiConfig {
                theme: "blue".to_string(),
                refresh: 0,
                sessions_path: None,
                clients: None,
                since: None,
                until: None,
                year: None,
                initial_tab: None,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        app.settings.tui_language = TuiLanguage::En;
        app.terminal_width = width;
        app.current_tab = Tab::Models;
        app.sort_field = SortField::Tokens;
        app.sort_direction = SortDirection::Descending;
        *app.group_by.borrow_mut() = group_by;
        app.data.models = vec![ModelUsage {
            model: "claude-opus-5".to_string(),
            color_key: "claude-opus-5".to_string(),
            provider: "anthropic".to_string(),
            client: "claude".to_string(),
            workspace_key: Some("/Users/z/tokscale".to_string()),
            workspace_label: Some("tokscale ⑃ main".to_string()),
            machine: None,
            tokens: Default::default(),
            cost: 12.5,
            performance: Default::default(),
            session_count: 1,
            group_key: String::new(),
            daily: Vec::new(),
        }];
        app
    }

    #[test]
    fn model_row_keeps_token_suffix_and_currency_precision_on_resize() {
        for width in [79, 80, 100, 120, 200] {
            let mut app = make_table_app(width, GroupBy::Model);
            let model = &mut app.data.models[0];
            model.tokens.input = 12_345_678;
            model.tokens.output = 543_210;
            model.cost = 128.88888;
            let [header, row] = render_table(&mut app, width);
            assert!(
                row.contains("claude-opus-5") && row.contains("12.9M") && row.contains("$128.89"),
                "{width}: {row}"
            );
            if width >= 80 {
                assert!(
                    header.contains("Cost/1M") && row.contains("$10.00"),
                    "{width}: {header}\n{row}"
                );
            }
        }
    }

    /// The rendered header row of the Models table.
    fn header_for(
        lang: TuiLanguage,
        cache_metric: CacheMetric,
        width: u16,
        group_by: GroupBy,
    ) -> String {
        let mut app = make_table_app(width, group_by);
        app.settings.tui_language = lang;
        app.settings.cache_metric = cache_metric;
        let [header, _] = render_table(&mut app, width);
        header
    }

    fn render_table(app: &mut App, width: u16) -> [String; 2] {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
        terminal
            .draw(|frame| render(frame, app, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        [1, 2].map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
    }

    fn labels(
        lang: TuiLanguage,
        metric: CacheMetric,
        group: &GroupBy,
        inner: u16,
    ) -> Vec<&'static str> {
        wide_columns(group, inner)
            .iter()
            .map(|(c, _)| c.label(lang, metric))
            .collect()
    }

    #[test]
    fn no_header_overflows_its_budget_in_any_language() {
        for cache_metric in [CacheMetric::Multiplier, CacheMetric::HitRate] {
            check_header_budgets(cache_metric);
        }
    }

    fn check_header_budgets(cache_metric: CacheMetric) {
        for group in [
            GroupBy::Model,
            GroupBy::WorkspaceModel,
            GroupBy::MachineModel,
        ] {
            for inner in [WORKSPACE_SURPLUS_MIN_WIDTH - 1, WORKSPACE_SURPLUS_MIN_WIDTH] {
                let columns = wide_columns(&group, inner);
                let widths: Vec<_> = columns
                    .iter()
                    .map(|&(_, w)| Constraint::Length(w))
                    .collect();
                let sortable: Vec<_> = columns
                    .iter()
                    .map(|(c, _)| c.sort_field().is_some())
                    .collect();
                for lang in TuiLanguage::ALL {
                    assert_header_layout_fits(
                        &format!("models(inner={inner},group={group:?})"),
                        lang,
                        &labels(lang, cache_metric, &group, inner),
                        &widths,
                        &sortable,
                    );
                }
            }
        }
    }

    #[test]
    fn every_language_renders_admitted_headers_in_full() {
        for cache_metric in [CacheMetric::Multiplier, CacheMetric::HitRate] {
            check_rendered_headers(cache_metric);
        }
    }

    fn check_rendered_headers(cache_metric: CacheMetric) {
        for group_by in [
            GroupBy::Model,
            GroupBy::WorkspaceModel,
            GroupBy::MachineModel,
        ] {
            for width in [80, 120, 195, 240] {
                for lang in TuiLanguage::ALL {
                    assert_headers_render_in_full(
                        &format!("models(width={width},group={group_by:?})"),
                        lang,
                        &header_for(lang, cache_metric, width, group_by.clone()),
                        &labels(lang, cache_metric, &group_by, width - 2),
                    );
                }
            }
        }
    }

    /// `machine,model` reuses the workspace layout with a Machine header in the
    /// Workspace slot, so its labels stay index-aligned with the widths.
    #[test]
    fn machine_layout_names_its_label_column_machine() {
        for lang in TuiLanguage::ALL {
            let machine = labels(lang, Default::default(), &GroupBy::MachineModel, 200);
            let workspace = labels(lang, Default::default(), &GroupBy::WorkspaceModel, 200);
            assert_eq!(machine.len(), workspace.len());
            assert_eq!(machine[1], tr(lang, MessageKey::ColMachine));
            for (index, (a, b)) in machine.iter().zip(&workspace).enumerate() {
                if index != 1 {
                    assert_eq!(a, b, "column {index} differs in {lang:?}");
                }
            }
        }
    }

    #[test]
    fn machine_rows_show_the_machine_before_the_model() {
        use crate::tui::data::ModelUsage;
        let row = ModelUsage {
            model: "gpt-5.4".to_string(),
            color_key: "gpt-5.4".to_string(),
            provider: "openai".to_string(),
            client: "codex".to_string(),
            workspace_key: None,
            workspace_label: None,
            machine: Some("steven".to_string()),
            tokens: Default::default(),
            cost: 0.0,
            performance: Default::default(),
            session_count: 1,
            group_key: String::new(),
            daily: Vec::new(),
        };
        assert_eq!(
            model_display_name(&row, &GroupBy::MachineModel),
            "steven / gpt-5.4"
        );
        assert_eq!(model_display_name(&row, &GroupBy::Model), "gpt-5.4");
    }
}
