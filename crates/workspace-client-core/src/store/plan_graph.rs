use crate::model::PlanItem;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const NW: f64 = 200.0;
const NH: f64 = 44.0;
const GAP: f64 = 48.0;
const ROW: f64 = 56.0;
const DUMMY: f64 = 14.0;
const BAND_W: f64 = 120.0;
const BAND_H: f64 = 160.0;
const HEAD: f64 = 28.0;
const CHANNEL: f64 = 72.0;
const PAD: f64 = 28.0;
const LANE_GAP: f64 = 16.0;

pub type GraphTopology = Vec<(String, Vec<String>)>;

pub fn topology_key(items: &[PlanItem]) -> GraphTopology {
    items
        .iter()
        .map(|item| (item.key.clone(), item.depends_on.clone()))
        .collect()
}

fn first_items(items: &[PlanItem]) -> Vec<&PlanItem> {
    let mut keys = HashSet::new();
    items.iter().filter(|item| keys.insert(&item.key)).collect()
}

pub fn plan_layers(input: &[PlanItem]) -> BTreeMap<String, usize> {
    let items = first_items(input);
    let ids: HashMap<_, _> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.key.as_str(), i))
        .collect();
    let mut result = vec![None; items.len()];
    let mut visiting = vec![false; items.len()];
    for start in 0..items.len() {
        if result[start].is_some() {
            continue;
        }
        visiting[start] = true;
        let mut stack = vec![(start, 0, 0)];
        while let Some((id, dep, depth)) = stack.last_mut() {
            if let Some(key) = items[*id].depends_on.get(*dep) {
                let Some(&next) = ids.get(key.as_str()) else {
                    *dep += 1;
                    continue;
                };
                if visiting[next] || result[next].is_some() {
                    *depth = (*depth).max(result[next].unwrap_or(0) + 1);
                    *dep += 1;
                } else {
                    visiting[next] = true;
                    stack.push((next, 0, 0));
                }
            } else {
                result[*id] = Some(*depth);
                visiting[*id] = false;
                stack.pop();
            }
        }
    }
    let used: BTreeMap<_, _> = result
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
        .map(|(i, d)| (d, i))
        .collect();
    items
        .into_iter()
        .zip(result)
        .map(|(item, d)| (item.key.clone(), used[&d.expect("visited")]))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GraphPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GraphBounds {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphTask {
    pub id: String,
    pub key: String,
    pub no: usize,
    pub layer: usize,
    pub lane: usize,
    pub bounds: GraphBounds,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphBand {
    pub id: String,
    pub layer: usize,
    pub keys: Vec<String>,
    pub bounds: GraphBounds,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathSegment {
    Move(GraphPoint),
    Line(GraphPoint),
    Cubic(GraphPoint, GraphPoint, GraphPoint),
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub real: Vec<(String, String)>,
    pub path: Vec<PathSegment>,
    pub label_at: GraphPoint,
    pub back: bool,
}

impl GraphEdge {
    pub fn count(&self) -> usize {
        self.real.len()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphLayer {
    pub layer: usize,
    pub x: f64,
    pub top: f64,
    pub w: f64,
    pub keys: Vec<String>,
    pub collapsed: bool,
    pub lanes: usize,
    pub band: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphLayout {
    pub tasks: Vec<GraphTask>,
    pub bands: Vec<GraphBand>,
    pub edges: Vec<GraphEdge>,
    pub layers: Vec<GraphLayer>,
    pub width: f64,
    pub height: f64,
    pub band_count: usize,
    pub layer_of: BTreeMap<String, usize>,
    pub vertex_of: BTreeMap<String, String>,
    pub boxes: BTreeMap<String, GraphBounds>,
    pub plan_order_crossings: usize,
    pub swept_crossings: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Task,
    Band,
    Dummy,
}

struct Vertex {
    id: String,
    kind: Kind,
    layer: usize,
    no: usize,
    lane: usize,
    rect: GraphBounds,
}

impl Vertex {
    fn new(id: String, kind: Kind, layer: usize, no: usize) -> Self {
        let (w, h) = match kind {
            Kind::Task => (NW, NH),
            Kind::Band => (BAND_W, BAND_H),
            Kind::Dummy => (0.0, 2.0),
        };
        Self {
            id,
            kind,
            layer,
            no,
            lane: 0,
            rect: GraphBounds {
                w,
                h,
                ..Default::default()
            },
        }
    }

    fn center(&self) -> f64 {
        self.rect.y + self.rect.h / 2.0
    }

    fn bounds(&self) -> GraphBounds {
        GraphBounds {
            x: round(self.rect.x),
            y: round(self.rect.y),
            ..self.rect
        }
    }
}

struct Column {
    width: f64,
    lanes: usize,
    rows: usize,
    tasks: Vec<usize>,
    dummies: Vec<usize>,
    band: Option<usize>,
    est: f64,
    x: f64,
    top: f64,
}

fn round(n: f64) -> f64 {
    (n * 10.0 + 0.5).floor() / 10.0
}
fn point(x: f64, y: f64) -> GraphPoint {
    GraphPoint {
        x: round(x),
        y: round(y),
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let m = values.len() / 2;
    if values.len() % 2 == 1 {
        values[m]
    } else {
        (values[m - 1] + values[m]) / 2.0
    }
}

/// The graph depends on topology and explicit collapse state, not task titles,
/// live status, search or viewport. Paths are world-space geometry.
pub fn layout(input: &[PlanItem], collapsed: impl IntoIterator<Item = usize>) -> GraphLayout {
    let items = first_items(input);
    if items.is_empty() {
        return GraphLayout::default();
    }
    let n = items.len();
    let layer_of = plan_layers(input);
    let count = layer_of.values().copied().max().expect("nonempty") + 1;
    let fold: HashSet<_> = collapsed.into_iter().collect();
    let mut layer_keys = vec![Vec::new(); count];
    let mut vertices = Vec::new();
    let mut columns = vec![Vec::new(); count];
    let mut vertex_ids = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        let layer = layer_of[&item.key];
        layer_keys[layer].push(item.key.clone());
        let index = if fold.contains(&layer) && !columns[layer].is_empty() {
            columns[layer][0]
        } else {
            let index = vertices.len();
            columns[layer].push(index);
            let vertex = if fold.contains(&layer) {
                Vertex::new(format!("b:{layer}"), Kind::Band, layer, i + 1)
            } else {
                Vertex::new(format!("t:{}", item.key), Kind::Task, layer, i + 1)
            };
            vertices.push(vertex);
            index
        };
        vertex_ids.insert(item.key.as_str(), index);
    }
    let mut aggregated = Vec::<((usize, usize), Vec<(String, String)>)>::new();
    let mut lookup = HashMap::new();
    for item in &items {
        let mut seen = HashSet::new();
        for dependency in item.depends_on.iter().filter(|dep| seen.insert(*dep)) {
            let Some(&from) = vertex_ids.get(dependency.as_str()) else {
                continue;
            };
            let to = vertex_ids[item.key.as_str()];
            if from == to {
                continue;
            }
            let at = *lookup.entry((from, to)).or_insert_with(|| {
                aggregated.push(((from, to), Vec::new()));
                aggregated.len() - 1
            });
            aggregated[at]
                .1
                .push((dependency.clone(), item.key.clone()));
        }
    }
    let chains: Vec<_> = aggregated
        .iter()
        .enumerate()
        .map(|(i, &((from, to), _))| {
            let mut chain = vec![from];
            let first = &vertices[from];
            let (start, end, no) = (first.layer + 1, vertices[to].layer, first.no);
            for (layer, column) in columns.iter_mut().enumerate().take(end).skip(start) {
                let id = vertices.len();
                vertices.push(Vertex::new(format!("d{i}_{layer}"), Kind::Dummy, layer, no));
                column.push(id);
                chain.push(id);
            }
            chain.push(to);
            chain
        })
        .collect();
    let mut up = vec![Vec::new(); vertices.len()];
    let mut down = up.clone();
    for chain in &chains {
        if vertices[*chain.last().expect("destination")].layer <= vertices[chain[0]].layer {
            continue;
        }
        for pair in chain.windows(2) {
            down[pair[0]].push(pair[1]);
            up[pair[1]].push(pair[0]);
        }
    }
    let mut positions = vec![0; vertices.len()];
    for column in &columns {
        index_column(column, &mut positions);
    }
    let plan_order_crossings = crossings(&columns, &down, &positions);
    let mut best = columns.clone();
    let mut swept_crossings = plan_order_crossings;
    for sweep in 0..8 {
        if sweep % 2 == 0 {
            for column in columns.iter_mut().skip(1) {
                sort_column(column, &vertices, &up, &mut positions);
            }
        } else {
            for column in columns.iter_mut().rev().skip(1) {
                sort_column(column, &vertices, &down, &mut positions);
            }
        }
        let count = crossings(&columns, &down, &positions);
        if count < swept_crossings {
            swept_crossings = count;
            best.clone_from(&columns);
        }
    }
    let threshold = 12.max((n as f64 * 0.5625 * 248.0 / 56.0).sqrt().round() as usize);
    let mut cols: Vec<_> = best
        .iter()
        .map(|col| {
            let tasks: Vec<_> = col
                .iter()
                .copied()
                .filter(|&id| vertices[id].kind == Kind::Task)
                .collect();
            let dummies: Vec<_> = col
                .iter()
                .copied()
                .filter(|&id| vertices[id].kind == Kind::Dummy)
                .collect();
            let band = col
                .iter()
                .copied()
                .find(|&id| vertices[id].kind == Kind::Band);
            let lanes = if band.is_none() && tasks.len() > threshold {
                tasks.len().div_ceil(threshold).min(8)
            } else {
                1
            };
            let rows = if lanes > 1 {
                tasks.len().div_ceil(lanes)
            } else {
                0
            };
            let cap = rows.saturating_sub(1) * 2;
            let width = if band.is_some() {
                BAND_W
            } else {
                lanes as f64 * NW + (lanes - 1) as f64 * LANE_GAP
            };
            let est = if band.is_some() {
                BAND_H + dummies.len() as f64 * DUMMY
            } else if lanes > 1 {
                rows as f64 * ROW + dummies.len().saturating_sub(cap) as f64 * DUMMY
            } else {
                tasks.len() as f64 * ROW + dummies.len() as f64 * DUMMY
            };
            Column {
                width,
                lanes,
                rows,
                tasks,
                dummies,
                band,
                est,
                x: 0.0,
                top: 0.0,
            }
        })
        .collect();
    let bands = wrap(&cols);
    let mut band_of = vec![0; cols.len()];
    for (index, band) in bands.iter().enumerate() {
        for &column in band {
            band_of[column] = index;
        }
    }
    place_vertices(&mut vertices, &cols, &best, &band_of, &up, &down);
    let mut bottoms = Vec::new();
    let (mut top, mut width) = (0.0, 0.0_f64);
    for band in &bands {
        let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
        for &layer in band {
            for &id in &best[layer] {
                min = min.min(vertices[id].rect.y);
                max = max.max(vertices[id].rect.y + vertices[id].rect.h);
            }
        }
        let mut x = PAD;
        for &layer in band {
            let column = &mut cols[layer];
            column.x = x;
            column.top = top;
            for &id in &best[layer] {
                let vertex = &mut vertices[id];
                vertex.rect.y += top + HEAD - min;
                vertex.rect.x = x + vertex.lane as f64 * (NW + LANE_GAP);
                if vertex.kind == Kind::Dummy {
                    vertex.rect.w = column.width;
                }
            }
            x += column.width + GAP;
        }
        width = width.max(x - GAP + PAD);
        let bottom = top + HEAD + (max - min);
        bottoms.push(bottom);
        top = bottom + CHANNEL;
    }
    let mut tracks = vec![0usize; bands.len()];
    let edges = aggregated
        .into_iter()
        .zip(chains)
        .map(|((_, real), chain)| {
            route(
                &vertices,
                &cols,
                &band_of,
                &bottoms,
                &mut tracks,
                real,
                chain,
            )
        })
        .collect();
    let tasks = items
        .iter()
        .filter_map(|item| {
            let v = &vertices[vertex_ids[item.key.as_str()]];
            (v.kind == Kind::Task).then(|| GraphTask {
                id: v.id.clone(),
                key: item.key.clone(),
                no: v.no,
                layer: v.layer,
                lane: v.lane,
                bounds: v.bounds(),
            })
        })
        .collect();
    let band_boxes = cols
        .iter()
        .filter_map(|col| {
            col.band.map(|id| {
                let v = &vertices[id];
                GraphBand {
                    id: v.id.clone(),
                    layer: v.layer,
                    keys: layer_keys[v.layer].clone(),
                    bounds: v.bounds(),
                }
            })
        })
        .collect();
    let layers = cols
        .iter()
        .enumerate()
        .map(|(layer, col)| GraphLayer {
            layer,
            x: round(col.x),
            top: round(col.top),
            w: col.width,
            keys: layer_keys[layer].clone(),
            collapsed: col.band.is_some(),
            lanes: col.lanes,
            band: band_of[layer],
        })
        .collect();
    let vertex_of = vertex_ids
        .into_iter()
        .map(|(key, id)| (key.into(), vertices[id].id.clone()))
        .collect();
    let boxes = vertices
        .into_iter()
        .filter(|v| v.kind != Kind::Dummy)
        .map(|v| (v.id.clone(), v.bounds()))
        .collect();
    GraphLayout {
        tasks,
        bands: band_boxes,
        edges,
        layers,
        width: round(width),
        height: round(top - CHANNEL + 8.0),
        band_count: bands.len(),
        layer_of,
        vertex_of,
        boxes,
        plan_order_crossings,
        swept_crossings,
    }
}

fn index_column(column: &[usize], positions: &mut [usize]) {
    for (rank, &id) in column.iter().enumerate() {
        positions[id] = rank;
    }
}

fn sort_column(
    column: &mut [usize],
    vertices: &[Vertex],
    neighbors: &[Vec<usize>],
    positions: &mut [usize],
) {
    let weights: HashMap<_, _> = column
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let near = &neighbors[id];
            (
                id,
                if near.is_empty() {
                    i as f64
                } else {
                    median(near.iter().map(|&id| positions[id] as f64).collect())
                },
            )
        })
        .collect();
    column.sort_by(|&a, &b| {
        weights[&a]
            .total_cmp(&weights[&b])
            .then(vertices[a].no.cmp(&vertices[b].no))
    });
    index_column(column, positions);
}

fn crossings(cols: &[Vec<usize>], down: &[Vec<usize>], pos: &[usize]) -> usize {
    let mut count = 0;
    for layers in cols.windows(2) {
        let mut tree = vec![0; layers[1].len() + 1];
        let mut seen = 0;
        for &id in &layers[0] {
            for &next in &down[id] {
                let mut i = pos[next] + 1;
                let mut cumulative = 0;
                while i > 0 {
                    cumulative += tree[i];
                    i &= i - 1;
                }
                count += seen - cumulative;
            }
            for &next in &down[id] {
                let mut i = pos[next] + 1;
                while i < tree.len() {
                    tree[i] += 1;
                    i += i & i.wrapping_neg();
                }
                seen += 1;
            }
        }
    }
    count
}

fn wrap(cols: &[Column]) -> Vec<Vec<usize>> {
    let total = cols.iter().map(|c| c.width).sum::<f64>() + GAP * (cols.len() - 1) as f64;
    let max = cols.iter().map(|c| c.width).fold(0.0, f64::max);
    let mut candidates = Vec::new();
    let mut best = 0.0_f64;
    for k in 1..=cols.len().min(20) {
        let mut cap = (total / k as f64).max(max);
        let bands = loop {
            let mut bands = vec![Vec::new()];
            let mut cur = -GAP;
            let mut index = 0;
            for (i, col) in cols.iter().enumerate() {
                if !bands[index].is_empty() && cur + GAP + col.width > cap {
                    bands.push(Vec::new());
                    index += 1;
                    cur = -GAP;
                }
                bands[index].push(i);
                cur += GAP + col.width;
            }
            if bands.len() <= k {
                break bands;
            }
            cap += 16.0;
        };
        let mut width = 0.0_f64;
        let mut h = CHANNEL * (bands.len() - 1) as f64;
        for band in &bands {
            width = width.max(
                band.iter().map(|&i| cols[i].width).sum::<f64>() + GAP * (band.len() - 1) as f64,
            );
            h += HEAD + band.iter().map(|&i| cols[i].est).fold(0.0, f64::max);
        }
        let fit = 1.0_f64.min(1352.0 / (width + 2.0 * PAD)).min(696.0 / h);
        best = best.max(fit);
        candidates.push((fit, bands));
    }
    candidates
        .into_iter()
        .find(|(fit, _)| *fit >= 0.95 * best)
        .expect("at least one band")
        .1
}

fn place_vertices(
    v: &mut [Vertex],
    cols: &[Column],
    order: &[Vec<usize>],
    bands: &[usize],
    up: &[Vec<usize>],
    down: &[Vec<usize>],
) {
    for (l, col) in cols.iter().enumerate() {
        if col.band.is_some() {
            for (i, &id) in col.dummies.iter().enumerate() {
                v[id].rect.y = BAND_H + 12.0 + i as f64 * DUMMY;
            }
        } else if col.lanes > 1 {
            for (i, &id) in col.tasks.iter().enumerate() {
                v[id].lane = i % col.lanes;
                v[id].rect.y = (i / col.lanes) as f64 * ROW;
            }
            let cap = 2 * col.rows.saturating_sub(1);
            let mut used = vec![0; col.rows.saturating_sub(1)];
            for (i, &id) in col.dummies.iter().enumerate() {
                if i < cap {
                    let mut gap =
                        (i * (col.rows - 1) / col.dummies.len().min(cap)).min(col.rows - 2);
                    while used[gap] >= 2 {
                        gap = (gap + 1) % (col.rows - 1);
                    }
                    v[id].rect.y = (gap + 1) as f64 * ROW - if used[gap] == 0 { 10.0 } else { 4.0 };
                    used[gap] += 1;
                } else {
                    v[id].rect.y = col.rows as f64 * ROW + (i - cap) as f64 * DUMMY;
                }
            }
        } else {
            let mut y = 0.0;
            for &id in &order[l] {
                v[id].rect.y = y;
                y += if v[id].kind == Kind::Task { ROW } else { DUMMY };
            }
        }
    }
    let place = |v: &mut [Vertex], l: usize, neighbors: &[Vec<usize>]| {
        let col = &cols[l];
        if col.band.is_some() {
            return;
        }
        if col.lanes > 1 {
            let centers: Vec<_> = col
                .tasks
                .iter()
                .flat_map(|&id| neighbors[id].iter().copied())
                .filter(|&id| bands[v[id].layer] == bands[l])
                .map(|id| v[id].center())
                .collect();
            if !centers.is_empty() {
                let dy = median(centers)
                    - (v[col.tasks[0]].rect.y + (col.rows as f64 * ROW - 12.0) / 2.0);
                for &id in col.tasks.iter().chain(&col.dummies) {
                    v[id].rect.y += dy;
                }
            }
        } else {
            let vertices = &order[l];
            let want: Vec<_> = vertices
                .iter()
                .map(|&id| {
                    let centers: Vec<_> = neighbors[id]
                        .iter()
                        .copied()
                        .filter(|&id| bands[v[id].layer] == bands[l])
                        .map(|id| v[id].center())
                        .collect();
                    if centers.is_empty() {
                        v[id].rect.y
                    } else {
                        median(centers) - v[id].rect.h / 2.0
                    }
                })
                .collect();
            let (mut lower, mut upper) = (want.clone(), want);
            for i in 1..vertices.len() {
                lower[i] = lower[i].max(lower[i - 1] + v[vertices[i - 1]].rect.h + 12.0);
            }
            for i in (0..vertices.len().saturating_sub(1)).rev() {
                upper[i] = upper[i].min(upper[i + 1] - v[vertices[i]].rect.h - 12.0);
            }
            for (i, &id) in vertices.iter().enumerate() {
                v[id].rect.y = (lower[i] + upper[i]) / 2.0;
            }
        }
    };
    for l in 0..cols.len() {
        place(v, l, up);
    }
    for l in (0..cols.len()).rev() {
        place(v, l, down);
    }
    for l in 0..cols.len() {
        place(v, l, up);
    }
    for (l, col) in cols.iter().enumerate() {
        let ids = &order[l];
        if col.band.is_some() || col.lanes > 1 || ids.len() < 2 {
            continue;
        }
        let natural: f64 = ids[..ids.len() - 1]
            .iter()
            .map(|&id| v[id].rect.h + 12.0)
            .sum();
        let (first, last) = (v[ids[0]].rect.y, v[ids[ids.len() - 1]].rect.y);
        if last - first > natural * 1.1 {
            let mut y = (first + last - natural) / 2.0;
            for &id in ids {
                v[id].rect.y = y;
                y += v[id].rect.h + 12.0;
            }
        }
    }
}

fn route(
    v: &[Vertex],
    cols: &[Column],
    band: &[usize],
    bottoms: &[f64],
    tracks: &mut [usize],
    real: Vec<(String, String)>,
    chain: Vec<usize>,
) -> GraphEdge {
    use PathSegment::{Cubic, Line, Move};
    let (a, last) = (&v[chain[0]], &v[*chain.last().expect("destination")]);
    let (from, to) = (a.id.clone(), last.id.clone());
    let back = last.layer <= a.layer;
    let mut path = Vec::new();
    let (mut px, mut py) = (a.rect.x + a.rect.w, a.center());
    path.push(Move(point(px, py)));
    let col = &cols[a.layer];
    if !back && a.kind == Kind::Task && a.lane < col.lanes - 1 {
        let gutter = a.rect.y + NH + 6.0;
        path.extend([
            Line(point(px + 8.0, py)),
            Line(point(px + 8.0, gutter)),
            Line(point(col.x + col.width, gutter)),
        ]);
        px = col.x + col.width;
        py = gutter;
    }
    let label_at = point(px + 10.0, py - 4.0);
    for pair in chain.windows(2) {
        let (prev, node) = (&v[pair[0]], &v[pair[1]]);
        let col = &cols[node.layer];
        let lane = node.kind == Kind::Task && node.lane > 0 && !back;
        let (qx, qy) = if lane {
            (col.x, node.rect.y - 6.0)
        } else {
            (node.rect.x, node.center())
        };
        let i = band[prev.layer];
        if !back && i != band[node.layer] {
            let t = tracks[i];
            tracks[i] += 1;
            let y = bottoms[i] + 8.0 + (t % 8) as f64 * 8.0;
            let offset = 16.0 + (t % 3) as f64 * 5.0;
            path.extend([
                Line(point(px + offset, py)),
                Line(point(px + offset, y)),
                Line(point(qx - offset, y)),
                Line(point(qx - offset, qy)),
                Line(point(qx, qy)),
            ]);
        } else {
            let mid = (px + qx) / 2.0;
            path.push(Cubic(point(mid, py), point(mid, qy), point(qx, qy)));
        }
        if node.kind == Kind::Dummy {
            path.push(Line(point(node.rect.x + node.rect.w, qy)));
        } else if lane {
            path.extend([
                Line(point(node.rect.x - 8.0, qy)),
                Line(point(node.rect.x - 8.0, node.center())),
                Line(point(node.rect.x, node.center())),
            ]);
        }
        px = node.rect.x
            + if node.kind == Kind::Dummy {
                node.rect.w
            } else {
                0.0
            };
        py = qy;
    }
    GraphEdge {
        id: format!("{from}>{to}"),
        from,
        to,
        real,
        path,
        label_at,
        back,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Adjacency {
    pub no: BTreeMap<String, usize>,
    pub needs: BTreeMap<String, Vec<String>>,
    pub unblocks: BTreeMap<String, Vec<String>>,
}

pub fn adjacency(input: &[PlanItem]) -> Adjacency {
    let items = first_items(input);
    let mut adj = Adjacency::default();
    for (i, item) in items.iter().enumerate() {
        adj.no.insert(item.key.clone(), i + 1);
        adj.needs.insert(item.key.clone(), Vec::new());
        adj.unblocks.insert(item.key.clone(), Vec::new());
    }
    for item in items {
        let mut seen = HashSet::new();
        for dep in item
            .depends_on
            .iter()
            .filter(|dep| seen.insert(*dep) && **dep != item.key)
        {
            if let Some(branch) = adj.unblocks.get_mut(dep) {
                branch.push(item.key.clone());
                adj.needs
                    .get_mut(&item.key)
                    .expect("plan item")
                    .push(dep.clone());
            }
        }
    }
    adj
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkMode {
    #[default]
    Direct,
    Chain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Links {
    pub needs: BTreeSet<String>,
    pub unblocks: BTreeSet<String>,
}

pub fn explicit_pick<'a>(adj: &Adjacency, key: Option<&'a str>) -> Option<&'a str> {
    key.filter(|key| adj.no.contains_key(*key))
}

pub fn links_of(adj: &Adjacency, key: Option<&str>, mode: LinkMode) -> Option<Links> {
    let key = explicit_pick(adj, key)?;
    let walk = |edges: &BTreeMap<String, Vec<String>>| {
        let mut stack = edges[key].clone();
        if mode == LinkMode::Direct {
            return stack.into_iter().collect();
        }
        let mut found = BTreeSet::new();
        while let Some(next) = stack.pop() {
            if next != key && found.insert(next.clone()) {
                stack.extend(edges[&next].iter().cloned());
            }
        }
        found
    };
    Some(Links {
        needs: walk(&adj.needs),
        unblocks: walk(&adj.unblocks),
    })
}

pub fn dependency_problem(
    items: &[PlanItem],
    dependent: &str,
    prerequisite: &str,
) -> Option<String> {
    let adj = adjacency(items);
    let number = adj.no.get(dependent).copied().unwrap_or_default();
    if dependent == prerequisite {
        return Some(format!(
            "Not applied: task {number} cannot wait for itself."
        ));
    }
    let Some(&prior) = adj.no.get(prerequisite) else {
        return Some(format!(
            "Not applied: there is no task {prerequisite} in this plan."
        ));
    };
    links_of(&adj, Some(prerequisite), LinkMode::Chain).filter(|links| links.needs.contains(dependent))
        .map(|_| format!("Not applied: {number} after {prior} makes a cycle, because {prior} already waits for {number}."))
}

pub fn graph_title(item: &PlanItem) -> &str {
    item.title
        .as_deref()
        .unwrap_or(&item.description)
        .split('\n')
        .next()
        .unwrap_or_default()
}

pub fn search_keys(items: &[PlanItem], query: &str) -> Option<Vec<String>> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return None;
    }
    let num = query.strip_prefix('#').unwrap_or(&query);
    let number: Option<usize> = num
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| num.parse().ok())
        .flatten();
    let mut out = Vec::new();
    for (i, item) in first_items(items).into_iter().enumerate() {
        if number == Some(i + 1) {
            out.insert(0, item.key.clone());
        } else if graph_title(item).to_lowercase().contains(&query) {
            out.push(item.key.clone());
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatusFilter {
    Needs,
    Problem,
    Working,
    Stopped,
    Review,
    Finish,
    Ready,
    Waiting,
    Done,
    Unknown,
}

pub type GraphFilter = BTreeSet<StatusFilter>;

pub const STATUS_FILTERS: [(StatusFilter, &str, &str); 10] = [
    (StatusFilter::Needs, "Needs you", "question"),
    (StatusFilter::Problem, "Problem", "alert"),
    (StatusFilter::Working, "Working", "loader"),
    (StatusFilter::Stopped, "Stopped", "pause"),
    (StatusFilter::Review, "In review", "eye"),
    (StatusFilter::Finish, "Ready to finish", "merge"),
    (StatusFilter::Ready, "Ready to start", "play"),
    (StatusFilter::Waiting, "Waiting", "hourglass"),
    (StatusFilter::Done, "Done", "check"),
    (StatusFilter::Unknown, "Unknown", "help"),
];

pub fn status_filter(
    backed: bool,
    unknown: Option<bool>,
    word: Option<(&str, &str)>,
    waits: bool,
) -> Option<StatusFilter> {
    use StatusFilter::*;
    if !backed {
        return None;
    }
    Some(match (unknown, word) {
        (None, _) | (_, None) => Unknown,
        (_, Some(("Conflict" | "Run failed", _))) => Problem,
        (Some(true), _) => Unknown,
        (_, Some((_, "unverified"))) => Problem,
        (_, Some((_, "ready"))) => Finish,
        (_, Some((_, "merged" | "closed"))) => Done,
        (_, Some(("Needs you", _))) => Needs,
        (_, Some(("Working", _))) => Working,
        (_, Some(("Paused" | "Stopping" | "Run cancelled", _))) => Stopped,
        (_, Some(("Review", _))) => Review,
        (_, Some(("Blocked", _))) => Waiting,
        (_, Some(("Next", _))) => Ready,
        (_, Some(("Queued", _))) => {
            if waits {
                Waiting
            } else {
                Ready
            }
        }
        _ => Unknown,
    })
}

pub fn graph_matches(
    items: &[PlanItem],
    query: &str,
    filter: &GraphFilter,
    status: &BTreeMap<String, Option<StatusFilter>>,
) -> Option<Vec<String>> {
    let search = search_keys(items, query);
    if filter.is_empty() {
        return search;
    }
    Some(
        search
            .unwrap_or_else(|| {
                first_items(items)
                    .into_iter()
                    .map(|item| item.key.clone())
                    .collect()
            })
            .into_iter()
            .filter(|key| {
                status
                    .get(key)
                    .copied()
                    .flatten()
                    .is_some_and(|s| filter.contains(&s))
            })
            .collect(),
    )
}

pub fn bounds_of<'a>(
    layout: &GraphLayout,
    keys: impl IntoIterator<Item = &'a str>,
) -> Option<GraphBounds> {
    keys.into_iter()
        .filter_map(|key| {
            layout
                .vertex_of
                .get(key)
                .and_then(|id| layout.boxes.get(id))
        })
        .copied()
        .reduce(|a, b| {
            let x = a.x.min(b.x);
            let y = a.y.min(b.y);
            GraphBounds {
                x,
                y,
                w: (a.x + a.w).max(b.x + b.w) - x,
                h: (a.y + a.h).max(b.y + b.h) - y,
            }
        })
}
