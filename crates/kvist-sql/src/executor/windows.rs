//! Window functions: `f(...) OVER (PARTITION BY ... ORDER BY ... ROWS BETWEEN ...)`.

use super::select::Bindings;
use super::*;

/// One partition, sorted.
struct Partition<'a> {
    /// Positions in the input.
    rows: &'a [usize],
    /// For each row, the range of rows that `ORDER BY` puts in the same place.
    peers: Vec<(usize, usize)>,
}

impl Session {
    /// The value of the window function call `call` for each of `rows`.
    pub(super) fn eval_window(
        &self,
        call: &Expr,
        bindings: &Bindings,
        rows: &[Vec<Value>],
        params: &[Value],
    ) -> SqlResult<Vec<Value>> {
        let Expr::Function {
            name,
            args,
            distinct,
            over: Some(spec),
            filter,
            ..
        } = call
        else {
            return Err(SqlError::internal("not a window function"));
        };
        let name = name.to_ascii_lowercase();
        let is_agg = is_agg_name(&name);
        if *distinct {
            return Err(SqlError::feature_not_supported(
                "DISTINCT is not implemented for window functions",
            ));
        }
        if filter.is_some() && !is_agg {
            return Err(SqlError::feature_not_supported(
                "FILTER is not implemented for non-aggregate window functions",
            ));
        }
        let eval = |expr: &Expr, row: usize| {
            let env = RowEnv {
                col_names: bindings,
                values: &rows[row],
                params,
                active_branch: &self.branch,
            };
            eval_expr(expr, &env)
        };
        let arg = |i: usize, row: usize| match args.get(i) {
            Some(e) => eval(e, row),
            None => Err(SqlError::Pg {
                code: "42883",
                message: format!("function {name}() needs more arguments"),
            }),
        };
        let int_arg = |i: usize, row: usize| arg(i, row)?.as_i64();

        let mut partitions: HashMap<GroupKey, Vec<usize>> = HashMap::new();
        for row in 0..rows.len() {
            let key = (spec.partition_by.iter())
                .map(|e| Ok(HashableValue::from_value(&eval(e, row)?)))
                .collect::<SqlResult<_>>()?;
            partitions.entry(GroupKey(key)).or_default().push(row);
        }

        let mut results = vec![Value::Null; rows.len()];
        for sorted in partitions.into_values() {
            let mut keyed = (sorted.into_iter())
                .map(|row| {
                    let keys = spec.order_by.iter().map(|ob| eval(&ob.expr, row));
                    Ok((keys.collect::<SqlResult<Vec<_>>>()?, row))
                })
                .collect::<SqlResult<Vec<_>>>()?;
            let compare = |a: &[Value], b: &[Value]| {
                (spec.order_by.iter().enumerate())
                    .map(|(i, ob)| compare_order_values(&a[i], &b[i], ob.asc, ob.nulls_first))
                    .find(|c| c.is_ne())
                    .unwrap_or(Ordering::Equal)
            };
            keyed.sort_by(|(a, _), (b, _)| compare(a, b));
            let mut peers = Vec::with_capacity(keyed.len());
            for group in keyed.chunk_by(|(a, _), (b, _)| compare(a, b).is_eq()) {
                let start = peers.len();
                peers.resize(start + group.len(), (start, start + group.len()));
            }
            let sorted: Vec<usize> = keyed.into_iter().map(|(_, row)| row).collect();
            let part = Partition {
                rows: &sorted,
                peers,
            };

            if is_agg {
                self.eval_window_aggregate(call, &part, spec, &eval, &mut results)?;
                continue;
            }
            let n = sorted.len();
            let mut dense_rank = 0;
            for (pos, &row) in sorted.iter().enumerate() {
                self.interrupt.tick()?;
                let (first_peer, peers_end) = part.peers[pos];
                dense_rank += i64::from(first_peer == pos);
                results[row] = match name.as_str() {
                    "row_number" => Value::Int64(pos as i64 + 1),
                    "rank" => Value::Int64(first_peer as i64 + 1),
                    "dense_rank" => Value::Int64(dense_rank),
                    "percent_rank" if n == 1 => Value::Float64(0.0),
                    "percent_rank" => Value::Float64(first_peer as f64 / (n - 1) as f64),
                    "cume_dist" => Value::Float64(peers_end as f64 / n as f64),
                    "ntile" => match int_arg(0, sorted[0])? {
                        None => Value::Null,
                        Some(k) if k <= 0 => {
                            return Err(SqlError::Pg {
                                code: "22014",
                                message: "argument of ntile must be greater than zero".into(),
                            });
                        }
                        Some(k) => {
                            // The first buckets get one row more if it does not add up.
                            let (n, pos) = (n as i64, pos as i64);
                            let (size, larger) = (n / k, n % k);
                            let in_larger = larger * (size + 1);
                            Value::Int64(if pos < in_larger {
                                pos / (size + 1) + 1
                            } else {
                                larger + (pos - in_larger) / size + 1
                            })
                        }
                    },
                    "lag" | "lead" => {
                        let offset = match args.len() {
                            0 | 1 => Some(1),
                            _ => int_arg(1, row)?,
                        };
                        let target = |offset: i64| {
                            let pos = pos as i64;
                            let target = match name.as_str() {
                                "lag" => pos.checked_sub(offset),
                                _ => pos.checked_add(offset),
                            };
                            sorted.get(usize::try_from(target?).ok()?).copied()
                        };
                        match offset {
                            None => Value::Null,
                            Some(offset) => match target(offset) {
                                Some(other) => arg(0, other)?,
                                None if args.len() > 2 => arg(2, row)?,
                                None => Value::Null,
                            },
                        }
                    }
                    "first_value" | "last_value" | "nth_value" => {
                        let (start, end) = part.frame(spec, pos, &eval)?;
                        let target = match name.as_str() {
                            "first_value" => Some(start),
                            "last_value" => end.checked_sub(1),
                            _ => match int_arg(1, row)? {
                                None => None,
                                Some(k) if k <= 0 => {
                                    return Err(SqlError::Pg {
                                        code: "22016",
                                        message: "argument of nth_value must be greater than zero"
                                            .into(),
                                    });
                                }
                                Some(k) => start.checked_add(k as usize - 1),
                            },
                        };
                        match target.filter(|t| (start..end).contains(t)) {
                            Some(t) => arg(0, sorted[t])?,
                            None => Value::Null,
                        }
                    }
                    _ => {
                        return Err(SqlError::Pg {
                            code: "42883",
                            message: format!("window function {name}() does not exist"),
                        });
                    }
                };
            }
        }
        Ok(results)
    }

    fn eval_window_aggregate(
        &self,
        call: &Expr,
        part: &Partition<'_>,
        spec: &WindowSpec,
        eval: &dyn Fn(&Expr, usize) -> SqlResult<Value>,
        results: &mut [Value],
    ) -> SqlResult<()> {
        let Expr::Function { args, filter, .. } = call else {
            return Err(SqlError::internal("not a window function"));
        };
        let empty = make_agg_state(call, &RowEnv::empty(&[], &self.branch));
        let add = |state: &mut AggState, row: usize| -> SqlResult<()> {
            self.interrupt.tick()?;
            if let Some(f) = filter
                && eval(f, row)?.as_bool()? != Some(true)
            {
                return Ok(());
            }
            match &args[..] {
                [] | [Expr::Wildcard] => state.update(&Value::Int64(1)),
                [key, value] if matches!(state, AggState::JsonObjectAgg { .. }) => {
                    state.update_pair(&eval(key, row)?, &eval(value, row)?);
                }
                [value, ..] => state.update(&eval(value, row)?),
            }
            Ok(())
        };
        // Frames mostly grow at the end only, so go on from the state of the row before.
        let mut state = empty.clone();
        let mut covered = (0, 0);
        let mut value = empty.clone().finalize();
        for (pos, &row) in part.rows.iter().enumerate() {
            let (start, end) = part.frame(spec, pos, eval)?;
            if (start, end) != covered {
                if start != covered.0 || end < covered.1 {
                    state = empty.clone();
                    covered = (start, start);
                }
                for &r in &part.rows[covered.1..end] {
                    add(&mut state, r)?;
                }
                covered = (start, end);
                value = state.clone().finalize();
            }
            results[row] = value.clone();
        }
        Ok(())
    }
}

impl Partition<'_> {
    /// The rows that the function looks at for the row at `pos`; the end is exclusive and never
    /// before the start.
    fn frame(
        &self,
        spec: &WindowSpec,
        pos: usize,
        eval: &dyn Fn(&Expr, usize) -> SqlResult<Value>,
    ) -> SqlResult<(usize, usize)> {
        let n = self.rows.len();
        let peers = self.peers[pos];
        let Some(frame) = &spec.frame else {
            return Ok((0, peers.1));
        };
        let distance = |e: &Expr| -> SqlResult<usize> {
            let distance = eval(e, self.rows[pos])?.as_i64()?;
            (distance.and_then(|d| usize::try_from(d).ok())).ok_or_else(|| SqlError::Pg {
                code: "22013",
                message: "frame offset must not be null or negative".into(),
            })
        };
        let current = if frame.by_rows { (pos, pos + 1) } else { peers };
        // The first row of the frame, or the last one if `is_end`, plus one for the end.
        let bound = |b: &FrameBound, is_end: bool| -> SqlResult<usize> {
            Ok(match b {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(e) => {
                    (pos + usize::from(is_end)).saturating_sub(distance(e)?)
                }
                FrameBound::CurrentRow if is_end => current.1,
                FrameBound::CurrentRow => current.0,
                FrameBound::Following(e) => {
                    (pos + usize::from(is_end)).saturating_add(distance(e)?)
                }
                FrameBound::UnboundedFollowing => n,
            }
            .min(n))
        };
        let start = bound(&frame.start, false)?;
        Ok((start, bound(&frame.end, true)?.max(start)))
    }
}
