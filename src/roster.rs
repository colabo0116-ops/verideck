//! 15종 비공집합 공급자 조합의 역할 바인딩, 프리셋, 교차 검토(Reviewer != Coder) 및 기밀 불변식.
use crate::config::{Class, Config, Provider, SeatPins};
use crate::util::Res;

pub const PRESET_NAMES: &[&str] = &["claude-local", "claude-gpt", "claude-gemini", "gpt-local", "all-4", "airgap-local"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatAssignment {
    pub drafter: Provider,
    pub coder: Provider,
    pub reviewer: Provider,
    pub cross_review: bool,
    pub fallbacks: Vec<Provider>,
}

pub fn builtin_preset(name: &str) -> Option<&'static [Provider]> {
    match name {
        "all-4" => Some(&[Provider::Claude, Provider::Codex, Provider::Gemini, Provider::Local]),
        "claude-gemini" => Some(&[Provider::Claude, Provider::Gemini]),
        "claude-local" => Some(&[Provider::Claude, Provider::Local]),
        "claude-gpt" | "claude-codex" => Some(&[Provider::Claude, Provider::Codex]),
        "gpt-local" | "codex-local" => Some(&[Provider::Codex, Provider::Local]),
        "airgap-local" => Some(&[Provider::Local]),
        _ => None,
    }
}

pub fn parse_agents_csv(csv: &str) -> Res<Vec<Provider>> {
    let mut out = Vec::new();
    for raw in csv.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            return Err("--agents 목록에 빈 공급자 이름이 있습니다".into());
        }
        let p = Provider::parse(s)?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() {
        return Err("--agents에 최소 1개 이상의 공급자를 지정하세요".into());
    }
    Ok(out)
}

pub fn resolve_active_pool(cfg: &Config, preset_opt: Option<&str>, agents_opt: Option<&str>) -> Res<Vec<Provider>> {
    let pool = if let Some(csv) = agents_opt {
        parse_agents_csv(csv)?
    } else if let Some(name) = preset_opt.or(cfg.binding_config().active_preset.as_deref()) {
        if let Some(custom) = cfg.preset(name) {
            if custom.enabled.is_empty() {
                return Err(format!("프리셋 '{name}'의 enabled 목록이 비어 있습니다"));
            }
            let mut v = Vec::new();
            for s in &custom.enabled {
                let p = Provider::parse(s)?;
                if !v.contains(&p) {
                    v.push(p);
                }
            }
            v
        } else if let Some(builtin) = builtin_preset(name) {
            builtin.to_vec()
        } else {
            return Err(format!("모르는 프리셋: {name} (사용 가능: {})", PRESET_NAMES.join(", ")));
        }
    } else {
        let enabled = cfg.enabled_providers();
        if enabled.is_empty() {
            return Err("켜진 공급자가 없습니다. `verideck enable <claude|local|codex|gemini> --accept`로 먼저 켜세요".into());
        }
        enabled
    };

    for p in &pool {
        if !cfg.enabled_provider(*p) {
            let name = p.as_str();
            return Err(format!("공급자 {name}가 꺼져 있습니다: verideck enable {name} --accept"));
        }
    }
    Ok(pool)
}

/// `(plan_arch, code_impl, audit)` 역량 가중치.
fn scores(p: Provider) -> (u8, u8, u8) {
    match p {
        Provider::Claude => (93, 96, 88),
        Provider::Codex => (96, 91, 94),
        Provider::Gemini => (87, 86, 95),
        Provider::Local => (72, 82, 80),
    }
}

fn pick_best(candidates: &[Provider], key: impl Fn(Provider) -> u8) -> Provider {
    candidates.iter().copied().max_by_key(|&p| key(p)).expect("non-empty candidates")
}

fn pinned(name: Option<&str>, candidates: &[Provider]) -> Option<Provider> {
    name.and_then(|s| Provider::parse(s).ok()).filter(|p| candidates.contains(p))
}

/// 검토를 맡기기 좋은 순서.
pub fn audit_order(mut providers: Vec<Provider>) -> Vec<Provider> {
    providers.sort_by_key(|&p| std::cmp::Reverse(scores(p).2));
    providers
}

pub fn bind_seats(active: &[Provider], repo_class: Class, allow_private: &[String], pins: &SeatPins, enforce_cross_audit: bool) -> Res<SeatAssignment> {
    let mut dedup = Vec::new();
    for &p in active {
        if !dedup.contains(&p) {
            dedup.push(p);
        }
    }
    if dedup.is_empty() {
        return Err("선택된 공급자가 없습니다".into());
    }

    let allowed: Vec<Provider> = match repo_class {
        Class::Secret => dedup.into_iter().filter(|p| !p.is_cloud()).collect(),
        Class::Private => dedup.into_iter().filter(|p| !p.is_cloud() || allow_private.iter().any(|a| a == p.as_str())).collect(),
        Class::Open => dedup,
    };

    if allowed.is_empty() {
        return Err(match repo_class {
            Class::Secret => "기밀 저장소는 로컬 모델만 쓸 수 있습니다(--agent local)".into(),
            Class::Private => "이 비공개 저장소의 코드를 보내도 되는 공급자가 고른 것 중에 없습니다. 보드의 저장소 설정이나 `verideck init <저장소> --class private --allow <공급자>`(이미 허용한 것도 모두 적기)로 허용하거나 로컬 모델(local)을 쓰세요".into(),
            Class::Open => "사용 가능한 공급자가 없습니다".into(),
        });
    }

    let coder = pinned(pins.coder.as_deref(), &allowed).unwrap_or_else(|| pick_best(&allowed, |p| scores(p).1));
    let drafter = pinned(pins.drafter.as_deref(), &allowed).unwrap_or_else(|| pick_best(&allowed, |p| scores(p).0));
    let reviewer = if allowed.len() >= 2 && enforce_cross_audit {
        let others: Vec<Provider> = allowed.iter().copied().filter(|&p| p != coder).collect();
        pinned(pins.reviewer.as_deref(), &others).unwrap_or_else(|| pick_best(&others, |p| scores(p).2))
    } else {
        pinned(pins.reviewer.as_deref(), &allowed).unwrap_or_else(|| pick_best(&allowed, |p| scores(p).2))
    };
    let cross_review = reviewer != coder;

    let mut fallbacks: Vec<Provider> = allowed.into_iter().filter(|&p| p != coder).collect();
    fallbacks.sort_by_key(|&a| std::cmp::Reverse(scores(a).1));

    Ok(SeatAssignment { drafter, coder, reviewer, cross_review, fallbacks })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_15_combinations_enforce_cross_audit_and_secret_invariants() {
        let all = [Provider::Claude, Provider::Local, Provider::Codex, Provider::Gemini];
        let allow_all = vec!["claude".into(), "codex".into(), "gemini".into()];
        let pins = SeatPins::default();

        for mask in 1u8..=15 {
            let pool: Vec<Provider> = (0..4).filter(|i| mask & (1 << i) != 0).map(|i| all[i]).collect();

            let open = bind_seats(&pool, Class::Open, &[], &pins, true).unwrap();
            assert!(pool.contains(&open.drafter) && pool.contains(&open.coder) && pool.contains(&open.reviewer));
            if pool.len() >= 2 {
                assert_ne!(open.reviewer, open.coder, "mask={mask} open violated reviewer != coder");
                assert!(open.cross_review);
            } else {
                assert!(!open.cross_review);
            }
            assert!(!open.fallbacks.contains(&open.coder));

            let priv_res = bind_seats(&pool, Class::Private, &["claude".into()], &pins, true);
            let allowed_priv: Vec<Provider> = pool.iter().copied().filter(|p| !p.is_cloud() || *p == Provider::Claude).collect();
            if allowed_priv.is_empty() {
                assert!(priv_res.is_err());
            } else {
                let b = priv_res.unwrap();
                assert!(allowed_priv.contains(&b.coder) && allowed_priv.contains(&b.reviewer) && allowed_priv.contains(&b.drafter));
                assert!(b.fallbacks.iter().all(|f| allowed_priv.contains(f)));
                if allowed_priv.len() >= 2 {
                    assert_ne!(b.reviewer, b.coder);
                }
            }

            let priv_all = bind_seats(&pool, Class::Private, &allow_all, &pins, true).unwrap();
            if pool.len() >= 2 {
                assert_ne!(priv_all.reviewer, priv_all.coder);
            }

            let sec = bind_seats(&pool, Class::Secret, &allow_all, &pins, true);
            if pool.contains(&Provider::Local) {
                let b = sec.unwrap();
                assert_eq!((b.drafter, b.coder, b.reviewer), (Provider::Local, Provider::Local, Provider::Local));
                assert!(!b.cross_review);
                assert!(b.fallbacks.is_empty(), "secret repo must have zero cloud fallbacks: {:?}", b.fallbacks);
            } else {
                assert!(sec.is_err());
            }
        }
    }

    #[test]
    fn presets_csv_and_pin_seat_with_fallback() {
        for name in PRESET_NAMES {
            assert!(builtin_preset(name).is_some(), "{name}");
        }
        assert_eq!(parse_agents_csv("codex, gemini, codex").unwrap(), vec![Provider::Codex, Provider::Gemini]);
        assert!(parse_agents_csv("").is_err());
        assert!(parse_agents_csv("codex,").is_err());

        let pins = SeatPins { drafter: Some("gemini".into()), coder: Some("local".into()), reviewer: Some("codex".into()) };
        let b = bind_seats(&[Provider::Claude, Provider::Local, Provider::Gemini], Class::Open, &[], &pins, true).unwrap();
        assert_eq!(b.drafter, Provider::Gemini);
        assert_eq!(b.coder, Provider::Local);
        assert_eq!(b.reviewer, Provider::Gemini);
        assert!(b.cross_review);

        let same_pin = SeatPins { drafter: None, coder: Some("claude".into()), reviewer: Some("claude".into()) };
        let b2 = bind_seats(&[Provider::Claude, Provider::Codex], Class::Open, &[], &same_pin, true).unwrap();
        assert_eq!(b2.coder, Provider::Claude);
        assert_eq!(b2.reviewer, Provider::Codex);
    }

    #[test]
    fn resolve_active_pool_respects_priority_and_enabled_gate() {
        let d = crate::util::TempDir::new("vd-roster-pool");
        std::fs::write(
            d.join("team.toml"),
            r#"
enabled = ["claude", "local"]

[presets.my-duo]
enabled = ["claude", "local"]

[binding]
active_preset = "my-duo"
"#,
        )
        .unwrap();
        let cfg = Config::load(&d).unwrap();
        assert_eq!(resolve_active_pool(&cfg, None, None).unwrap(), vec![Provider::Claude, Provider::Local]);
        assert_eq!(resolve_active_pool(&cfg, Some("airgap-local"), None).unwrap(), vec![Provider::Local]);
        assert_eq!(resolve_active_pool(&cfg, Some("airgap-local"), Some("claude")).unwrap(), vec![Provider::Claude]);
        assert!(resolve_active_pool(&cfg, Some("claude-gpt"), None).unwrap_err().contains("enable codex"));
    }
}
