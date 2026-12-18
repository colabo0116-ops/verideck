//! 3-OS(macOS · Linux · Windows 11) 플랫폼 백엔드가 공유하는 순수 파싱·검증 로직.
//! 모든 OS에서 항상 컴파일되고 단위 테스트로 검증된다.
#![allow(dead_code)]
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Apple,
    Nvidia,
    Amd,
    Intel,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTopology {
    Unified,
    Discrete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpuDevice {
    pub name: String,
    pub vendor: GpuVendor,
    pub vram_total_bytes: u64,
    pub vram_free_bytes: Option<u64>,
    pub dedicated_carveout_bytes: Option<u64>,
    pub topology: MemoryTopology,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HardwareProfile {
    pub cpu_brand: String,
    pub physical_cores: u32,
    pub logical_cores: u32,
    pub ram_total_bytes: u64,
    pub ram_available_bytes: Option<u64>,
    pub pagefile_bytes: Option<u64>,
    pub gpus: Vec<GpuDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalTierRecommendation {
    pub label: String,
    pub summary: String,
    pub max_context_tokens: u64,
    pub effective_budget_bytes: u64,
    pub advisories: Vec<String>,
}

pub fn format_bytes_gib(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

fn parse_meminfo_kb(line: &str) -> Option<u64> {
    let (_, rest) = line.split_once(':')?;
    let kb = rest.split_ascii_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb.saturating_mul(1024))
}

/// Linux `/proc/meminfo`에서 `(총 RAM, 가용 RAM)`을 바이트 단위로 추출한다.
pub fn parse_linux_meminfo(content: &str) -> (u64, Option<u64>) {
    let (mut total, mut avail, mut free, mut buffers, mut cached) = (0u64, None, 0u64, 0u64, 0u64);
    for line in content.lines() {
        if line.starts_with("MemTotal:") {
            total = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("MemAvailable:") {
            avail = parse_meminfo_kb(line);
        } else if line.starts_with("MemFree:") {
            free = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("Buffers:") {
            buffers = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("Cached:") {
            cached = parse_meminfo_kb(line).unwrap_or(0);
        }
    }
    let fallback_sum = free.saturating_add(buffers).saturating_add(cached);
    let fallback_avail = (fallback_sum > 0).then_some(fallback_sum);
    (total, avail.or(fallback_avail).map(|a| if total > 0 { a.min(total) } else { a }))
}

fn parse_finite_cgroup_limit(text: Option<&str>, max_sane: u64) -> Option<u64> {
    let t = text?.trim();
    if t.is_empty() || t == "max" {
        return None;
    }
    let val = t.parse::<u64>().ok()?;
    (val > 0 && val < max_sane).then_some(val)
}

fn parse_kv_bytes(text: Option<&str>, keys: &[&str]) -> u64 {
    let Some(t) = text else { return 0 };
    for key in keys {
        for line in t.lines() {
            let mut it = line.split_ascii_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next())
                && k == *key
                && let Ok(bytes) = v.parse::<u64>()
            {
                return bytes;
            }
        }
    }
    0
}

/// Linux `/proc/self/cgroup`에서 `(v2_subpath, v1_memory_subpath)` 상대 경로를 추출한다.
/// 루트(`/`)이거나 `..`·`.`·제어문자가 포함된 경로는 안전을 위해 `None`으로 건너뛴다.
pub fn parse_proc_self_cgroup(content: &str) -> (Option<String>, Option<String>) {
    let clean_subpath = |raw: &str| -> Option<String> {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return None;
        }
        if trimmed.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
            return None;
        }
        Some(trimmed.to_string())
    };
    let mut v2 = None;
    let mut v1_mem = None;
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(hier), Some(ctrls), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if hier == "0" && ctrls.is_empty() && v2.is_none() {
            v2 = clean_subpath(path);
        } else if ctrls.split(',').any(|c| c == "memory") && v1_mem.is_none() {
            v1_mem = clean_subpath(path);
        }
    }
    (v2, v1_mem)
}

/// Linux cgroup v2(`memory.max`/`memory.high`/`memory.current`/`memory.stat`) 또는
/// cgroup v1(`memory.limit_in_bytes`/`memory.usage_in_bytes`/`memory.stat`) 메모리 상한을 파싱한다.
pub fn parse_cgroup_memory_limit(
    v2_max: Option<&str>,
    v2_high: Option<&str>,
    v2_current: Option<&str>,
    v2_stat: Option<&str>,
    v1_limit: Option<&str>,
    v1_usage: Option<&str>,
    v1_stat: Option<&str>,
) -> (Option<u64>, Option<u64>) {
    let max_v2 = parse_finite_cgroup_limit(v2_max, 1u64 << 60);
    let high_v2 = parse_finite_cgroup_limit(v2_high, 1u64 << 60);
    let v2_cap = match (max_v2, high_v2) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(limit) = v2_cap {
        let avail = parse_finite_cgroup_limit(v2_current, 1u64 << 60).map(|cur| {
            let clean_cache = parse_kv_bytes(v2_stat, &["inactive_file", "file"]);
            limit.saturating_sub(cur.saturating_sub(clean_cache))
        });
        return (Some(limit), avail);
    }
    if let Some(limit) = parse_finite_cgroup_limit(v1_limit, 1u64 << 50) {
        let avail = parse_finite_cgroup_limit(v1_usage, 1u64 << 50).map(|usage| {
            let clean_cache = parse_kv_bytes(v1_stat, &["total_inactive_file", "inactive_file", "cache"]);
            limit.saturating_sub(usage.saturating_sub(clean_cache))
        });
        return (Some(limit), avail);
    }
    (None, None)
}

/// 호스트 RAM을 컨테이너 cgroup 메모리 상한으로 클램프한다.
pub fn apply_cgroup_memory_clamp(host_total: u64, host_avail: Option<u64>, cgroup_limit: Option<u64>, cgroup_avail: Option<u64>) -> (u64, Option<u64>) {
    let total = match cgroup_limit {
        Some(lim) if lim > 0 && (host_total == 0 || lim < host_total) => lim,
        _ => host_total,
    };
    let avail = match (host_avail, cgroup_avail) {
        (Some(h), Some(c)) => Some(h.min(c)),
        (Some(h), None) => Some(h),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
    .map(|a| if total > 0 { a.min(total) } else { a });
    (total, avail)
}

/// Linux `/proc/cpuinfo`에서 `(브랜드명, 물리 코어 수, 논리 스레드 수)`를 추출한다.
pub fn parse_linux_cpuinfo(content: &str) -> (String, u32, u32) {
    let mut brand = String::new();
    let mut logical = 0u32;
    let mut cur_phys: Option<u32> = None;
    let mut cur_core: Option<u32> = None;
    let mut cur_cpu_cores: Option<u32> = None;
    let mut distinct_cores: HashSet<(u32, u32)> = HashSet::new();
    let mut cores_by_pkg: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();

    let flush =
        |phys: &mut Option<u32>, core: &mut Option<u32>, cpu_cores: &mut Option<u32>, distinct: &mut HashSet<(u32, u32)>, pkgs: &mut std::collections::HashMap<u32, u32>| {
            if let Some(p) = *phys {
                if let Some(c) = *core {
                    distinct.insert((p, c));
                }
                if let Some(cc) = *cpu_cores {
                    pkgs.entry(p).or_insert(cc);
                }
            }
            *phys = None;
            *core = None;
            *cpu_cores = None;
        };

    for line in content.lines() {
        if line.trim().is_empty() {
            flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let key = k.trim();
        let val = v.trim();
        match key {
            "processor" => {
                if cur_phys.is_some() || cur_core.is_some() || cur_cpu_cores.is_some() {
                    flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);
                }
                logical += 1;
            }
            "model name" | "Hardware" | "Processor" | "cpu model" if brand.is_empty() && !val.is_empty() => {
                brand = val.to_string();
            }
            "physical id" => cur_phys = val.parse().ok(),
            "core id" => cur_core = val.parse().ok(),
            "cpu cores" => cur_cpu_cores = val.parse().ok(),
            _ => {}
        }
    }
    flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);

    let physical = if !distinct_cores.is_empty() {
        distinct_cores.len() as u32
    } else if !cores_by_pkg.is_empty() {
        cores_by_pkg.values().copied().sum::<u32>()
    } else {
        logical
    };
    (brand, physical.max(1), logical.max(physical).max(1))
}

/// AMD KFD `/sys/class/kfd/kfd/topology/nodes/<N>/properties`에서
/// `(cpu_cores_count, simd_count, drm_render_minor)`를 파싱한다.
pub fn parse_kfd_node_properties(content: &str) -> (u32, u32, u32) {
    let (mut cpu_cores, mut simd_count, mut render_minor) = (0u32, 0u32, 0u32);
    for line in content.lines() {
        let mut it = line.split_ascii_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else { continue };
        let Ok(n) = v.parse::<u32>() else { continue };
        match k {
            "cpu_cores_count" => cpu_cores = n,
            "simd_count" => simd_count = n,
            "drm_render_minor" => render_minor = n,
            _ => {}
        }
    }
    (cpu_cores, simd_count, render_minor)
}

/// Linux AMD DRM sysfs(`mem_info_vram_total`, `mem_info_vram_used`, `mem_info_gtt_total`)를 해석한다.
/// APU는 `MemoryTopology::Unified`와 `dedicated_carveout_bytes`로 표시해 실효 RAM 이중 계산을 막는다.
pub fn parse_amd_drm_gpu(
    name: &str,
    vram_total_text: Option<&str>,
    vram_used_text: Option<&str>,
    gtt_total_text: Option<&str>,
    is_apu_hint: bool,
    _host_ram_total: u64,
) -> Option<GpuDevice> {
    let parse_u64 = |s: Option<&str>| s.and_then(|t| t.trim().parse::<u64>().ok());
    let vram_total = parse_u64(vram_total_text).unwrap_or(0);
    let vram_used = parse_u64(vram_used_text);
    let gtt_total = parse_u64(gtt_total_text).unwrap_or(0);
    if vram_total == 0 && gtt_total == 0 {
        return None;
    }
    let clean_name = if name.trim().is_empty() { "AMD GPU" } else { name.trim() }.to_string();
    if is_apu_hint {
        let effective_pool = gtt_total.max(vram_total);
        return Some(GpuDevice {
            name: clean_name,
            vendor: GpuVendor::Amd,
            vram_total_bytes: effective_pool,
            vram_free_bytes: None,
            dedicated_carveout_bytes: (vram_total > 0).then_some(vram_total),
            topology: MemoryTopology::Unified,
        });
    }
    Some(GpuDevice {
        name: clean_name,
        vendor: GpuVendor::Amd,
        vram_total_bytes: vram_total,
        vram_free_bytes: vram_used.map(|u| vram_total.saturating_sub(u)),
        dedicated_carveout_bytes: None,
        topology: MemoryTopology::Discrete,
    })
}

/// `nvidia-smi --query-gpu=name,memory.total,memory.free --format=csv,noheader,nounits` 출력을 파싱한다.
pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<GpuDevice> {
    let mut out = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 3 {
            continue;
        }
        let Ok(total_mib) = cols[1].parse::<u64>() else { continue };
        let free_mib = cols[2].parse::<u64>().ok();
        out.push(GpuDevice {
            name: cols[0].to_string(),
            vendor: GpuVendor::Nvidia,
            vram_total_bytes: total_mib.saturating_mul(MIB),
            vram_free_bytes: free_mib.map(|m| m.saturating_mul(MIB)),
            dedicated_carveout_bytes: None,
            topology: MemoryTopology::Discrete,
        });
    }
    out
}

fn parse_size_label_bytes(label: &str) -> Option<u64> {
    let mut it = label.split_ascii_whitespace();
    let num = it.next()?.parse::<f64>().ok()?;
    let unit = it.next()?.to_ascii_lowercase();
    let mult = match unit.as_str() {
        "tb" | "tib" => (GIB as f64) * 1024.0,
        "gb" | "gib" => GIB as f64,
        "mb" | "mib" => MIB as f64,
        "kb" | "kib" => 1024.0,
        "b" | "bytes" => 1.0,
        _ => return None,
    };
    let prod = num * mult;
    (num.is_finite() && num > 0.0 && prod.is_finite()).then_some(prod as u64)
}

fn detect_gpu_vendor(text: &str) -> GpuVendor {
    let low = text.to_ascii_lowercase();
    if low.contains("apple") {
        GpuVendor::Apple
    } else if low.contains("nvidia") || low.contains("ven_10de") {
        GpuVendor::Nvidia
    } else if low.contains("amd") || low.contains("ati") || low.contains("radeon") || low.contains("ven_1002") {
        GpuVendor::Amd
    } else if low.contains("intel") || low.contains("ven_8086") {
        GpuVendor::Intel
    } else {
        GpuVendor::Unknown
    }
}

/// macOS `/usr/sbin/system_profiler SPDisplaysDataType -json` 출력을 파싱한다.
pub fn parse_macos_sp_displays_json(json_text: &str) -> Vec<GpuDevice> {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else { return Vec::new() };
    let Some(items) = val["SPDisplaysDataType"].as_array() else { return Vec::new() };
    let mut out = Vec::new();
    for item in items {
        let name = item["sppci_model"].as_str().or_else(|| item["_name"].as_str()).unwrap_or("GPU").trim().to_string();
        let vendor_hint = item["spdisplays_vendor"].as_str().unwrap_or("");
        let vendor = detect_gpu_vendor(&format!("{vendor_hint} {name}"));
        let discrete_vram = item["spdisplays_vram"].as_str().and_then(parse_size_label_bytes);
        let shared_vram = item["spdisplays_vram_shared"].as_str().and_then(parse_size_label_bytes);
        let (vram_total_bytes, topology) = if vendor == GpuVendor::Apple {
            (shared_vram.or(discrete_vram).unwrap_or(0), MemoryTopology::Unified)
        } else if let Some(d) = discrete_vram {
            (d, MemoryTopology::Discrete)
        } else if let Some(s) = shared_vram {
            (s, MemoryTopology::Unified)
        } else {
            continue;
        };
        out.push(GpuDevice { name, vendor, vram_total_bytes, vram_free_bytes: None, dedicated_carveout_bytes: None, topology });
    }
    out
}

/// Windows Registry `HardwareInformation.qwMemorySize` 바이트 배열을 64-bit VRAM 용량으로 디코딩한다.
/// 4 GiB 초과 GPU를 정확히 보존하기 위해 8바이트 리틀엔디언(`u64::from_le_bytes`)을 우선 사용한다.
pub fn decode_reg_vram_qword(bytes: &[u8]) -> Option<u64> {
    if bytes.len() == 8 {
        let val = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]);
        return (val > 0).then_some(val);
    }
    if bytes.len() == 4 {
        let val = u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        return (val > 0).then_some(val);
    }
    None
}

/// Windows Registry `HardwareInformation.qwMemorySize`로 읽은 GPU를 외장/통합 토폴로지로 분류한다.
/// Intel UHD/Iris Xe 등 내장 GPU나 소용량 AMD APU는 DVMT/카브아웃(128 MiB~2 GiB)을 보고하므로
/// `MemoryTopology::Unified`로 분류해 `recommend_local_tier`가 시스템 RAM 기준 예산을 사용하게 한다.
pub fn classify_windows_reg_gpu(name: &str, vendor: GpuVendor, vram_bytes: u64) -> GpuDevice {
    let low = name.to_ascii_lowercase();
    let is_intel_igpu = vendor == GpuVendor::Intel && vram_bytes <= 2 * GIB && (!low.contains("arc") || vram_bytes < GIB);
    let is_amd_apu = vendor == GpuVendor::Amd
        && (vram_bytes <= GIB
            || (vram_bytes <= 2 * GIB
                && (low.contains("radeon graphics")
                    || low.contains("radeon(tm) graphics")
                    || low.contains("vega")
                    || low.contains("integrated")
                    || low.contains("apu")
                    || low.contains("780m")
                    || low.contains("760m")
                    || low.contains("890m")
                    || low.contains("880m")
                    || low.contains("8060s"))));
    let clean_name = name.trim().to_string();
    if is_intel_igpu || is_amd_apu {
        GpuDevice {
            name: clean_name,
            vendor,
            vram_total_bytes: 0,
            vram_free_bytes: None,
            dedicated_carveout_bytes: (vram_bytes > 0).then_some(vram_bytes),
            topology: MemoryTopology::Unified,
        }
    } else {
        GpuDevice { name: clean_name, vendor, vram_total_bytes: vram_bytes, vram_free_bytes: None, dedicated_carveout_bytes: None, topology: MemoryTopology::Discrete }
    }
}

/// 하드웨어 프로파일을 바탕으로 로컬 모델/양자화/컨텍스트 권장 등급을 계산한다.
pub fn recommend_local_tier(hw: &HardwareProfile) -> LocalTierRecommendation {
    let mut advisories = Vec::new();
    let ram = hw.ram_total_bytes;

    let discrete_gpus: Vec<&GpuDevice> = hw.gpus.iter().filter(|g| g.topology == MemoryTopology::Discrete && g.vram_total_bytes > 0).collect();
    let unified_gpu = hw.gpus.iter().find(|g| g.topology == MemoryTopology::Unified);

    let effective_budget_bytes = if let Some(primary) = discrete_gpus.iter().copied().max_by_key(|g| g.vram_total_bytes) {
        let reserve = (primary.vram_total_bytes / 20).min(1536 * MIB);
        let budget = primary.vram_total_bytes.saturating_sub(reserve);
        if discrete_gpus.len() > 1 {
            advisories.push(format!("외장 GPU {}개가 감지됨 — 기본 산정은 최대 VRAM GPU({}) 기준입니다.", discrete_gpus.len(), primary.name));
        }
        let ram_headroom = hw.ram_available_bytes.unwrap_or(ram);
        if ram_headroom >= 16 * GIB && budget < 32 * GIB {
            advisories.push(format!("시스템 RAM 여유({})를 KV 캐시/부분 CPU 오프로드로 보조 활용할 수 있습니다.", format_bytes_gib(ram_headroom)));
        }
        budget
    } else if let Some(ugpu) = unified_gpu {
        let reserve = if ram >= 64 * GIB { ram.saturating_mul(3) / 10 } else { (ram.saturating_mul(15) / 100).max(7 * GIB) };
        let mut budget = ram.saturating_sub(reserve);
        if ugpu.vendor == GpuVendor::Apple {
            let apple_cap = ram.saturating_mul(3) / 4;
            budget = budget.min(apple_cap);
            if ugpu.vram_total_bytes > 0 && ugpu.vram_total_bytes < budget {
                budget = ugpu.vram_total_bytes;
            }
        }
        if let Some(carve) = ugpu.dedicated_carveout_bytes
            && carve > 0
        {
            advisories.push(format!(
                "통합 메모리 APU 전용 카브아웃({})을 RAM과 이중 계산하지 않고 통합 예산({})으로 산정했습니다.",
                format_bytes_gib(carve),
                format_bytes_gib(budget)
            ));
        }
        if ram <= 8 * GIB {
            advisories.push("통합 메모리 8 GiB 이하 환경에서는 OS 예약 영역으로 인해 로컬 코딩 에이전트 여유 메모리가 매우 적습니다.".into());
        }
        budget
    } else {
        let reserve = if ram >= 64 * GIB { ram.saturating_mul(3) / 10 } else { (ram.saturating_mul(15) / 100).max(7 * GIB) };
        advisories.push("지원 GPU가 감지되지 않아 CPU 추론 기준으로 산정했습니다(응답 속도가 느릴 수 있음).".into());
        ram.saturating_sub(reserve)
    };

    if let Some(pf) = hw.pagefile_bytes
        && pf < 4 * GIB
    {
        advisories.push(format!("Windows 페이지파일이 4 GiB 미만({})입니다 — 대형 모델 로드 시 OOM 방지를 위해 4 GiB 이상을 권장합니다.", format_bytes_gib(pf)));
    }

    let (label, max_context_tokens) = if effective_budget_bytes < 5 * GIB {
        ("<= 3B–4B Q4_K_M @ 8K", 8_192)
    } else if effective_budget_bytes < 14 * GIB {
        ("7B–9B Q4_K_M @ 32K", 32_768)
    } else if effective_budget_bytes < 32 * GIB {
        ("14B–32B Q4_K_M / 30B-A3B MoE @ 32K", 32_768)
    } else if effective_budget_bytes < 56 * GIB {
        ("32B Q4–Q6 / ~70B IQ4 @ 64K", 65_536)
    } else {
        ("70B+ Q4 / Large MoE @ 64K–128K", 131_072)
    };

    LocalTierRecommendation {
        label: label.to_string(),
        summary: format!("{label} (실효 예산 ~{})", format_bytes_gib(effective_budget_bytes)),
        max_context_tokens,
        effective_budget_bytes,
        advisories,
    }
}

/// Linux `/proc/<pid>/stat`에서 프로세스 시작 시각(`starttime`, 필드 22 = `)` 뒤 20번째 토큰)을 추출한다.
/// 프로세스 이름(`comm`)에 공백이나 괄호가 포함돼도 마지막 `')'`를 기준으로 파싱해 안전하다.
pub fn parse_proc_stat_starttime(stat_content: &str) -> Option<u64> {
    parse_proc_stat_ppid_and_starttime(stat_content).map(|(_, st)| st)
}

/// Linux `/proc/<pid>/stat`에서 `(ppid, starttime)`을 추출한다.
pub fn parse_proc_stat_ppid_and_starttime(stat_content: &str) -> Option<(i32, u64)> {
    let rparen = stat_content.rfind(')')?;
    let after = stat_content.get(rparen + 1..)?.trim_start();
    // `)` 바로 다음 필드가 index 0 (`state`), index 1이 `ppid`, index 19가 `starttime`(전체 22번째 필드).
    let mut fields = after.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<i32>().ok()?;
    let starttime = fields.nth(17)?.parse::<u64>().ok()?;
    Some((ppid, starttime))
}

fn is_loopback_proc_hex(hex_ip: &str, is_v6: bool) -> bool {
    if !is_v6 {
        return hex_ip.eq_ignore_ascii_case("0100007F");
    }
    hex_ip.eq_ignore_ascii_case("00000000000000000000000001000000") || hex_ip.eq_ignore_ascii_case("0000000000000000FFFF00000100007F")
}

/// Linux `/proc/net/tcp` · `/proc/net/tcp6` 내용을 검사해 `port` 리스너가 모두 루프백이며
/// 이 격리 소켓 집합(`member_inodes`)에 속하는지 확인한다. `0.0.0.0` / `::` 또는 외부 PID는 즉시 거부한다.
pub fn check_proc_net_listeners(tcp4: &str, tcp6: &str, port: u16, member_inodes: &HashSet<u64>) -> bool {
    let mut found = false;
    for (table, is_v6) in [(tcp4, false), (tcp6, true)] {
        for line in table.lines().skip(1) {
            let cols: Vec<&str> = line.split_ascii_whitespace().collect();
            if cols.len() <= 9 {
                continue;
            }
            // state "0A" == TCP_LISTEN
            if !cols[3].eq_ignore_ascii_case("0A") {
                continue;
            }
            let Some((hex_ip, hex_port)) = cols[1].split_once(':') else { continue };
            let Ok(listen_port) = u16::from_str_radix(hex_port, 16) else { continue };
            if listen_port != port {
                continue;
            }
            if !is_loopback_proc_hex(hex_ip, is_v6) {
                return false;
            }
            let Ok(inode) = cols[9].parse::<u64>() else { return false };
            if inode == 0 || !member_inodes.contains(&inode) {
                return false;
            }
            found = true;
        }
    }
    found
}

/// Windows `GetExtendedTcpTable` 등에서 얻은 `(ip, port, owning_pid)` 목록을 검증한다.
pub fn check_ip_port_listeners(rows: &[(&str, u16, u32)], port: u16, member_pids: &[u32]) -> bool {
    let mut found = false;
    for &(ip, listen_port, pid) in rows {
        if listen_port != port {
            continue;
        }
        if ip != "127.0.0.1" && ip != "::1" {
            return false;
        }
        if pid == 0 || !member_pids.contains(&pid) {
            return false;
        }
        found = true;
    }
    found
}

/// Windows verbatim 경로(`\\?\C:\...`, `\\?\UNC\server\share\...`) 접두사를 표준 경로로 정규화한다.
pub fn strip_win_verbatim(p: &str) -> String {
    if let Some(unc) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        p.to_string()
    }
}

fn is_win_or_posix_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    Path::new(s).is_absolute() || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || s.starts_with(r"\\")
}

/// 현재 작업 디렉터리(CWD)를 절대 탐색하지 않고 신뢰된 절대 디렉터리 목록에서만 Windows 실행 파일을 찾는다.
pub fn resolve_safe_windows_binary(cmd: &str, search_dirs: &[PathBuf], pathext: &[&str]) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.chars().any(char::is_control) {
        return None;
    }
    let has_sep = cmd.contains('/') || cmd.contains('\\');
    let has_ext = Path::new(cmd).file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains('.'));
    let exts: Vec<&str> = if has_ext { vec![""] } else { pathext.iter().copied().chain([""]).collect() };

    if is_win_or_posix_absolute(cmd) {
        for ext in &exts {
            let cand = PathBuf::from(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    // `.\evil.exe` 등 상대 경로 지정은 CWD 하이재킹 위험이므로 거부한다.
    if has_sep {
        return None;
    }
    for dir in search_dirs {
        let dir_str = dir.to_string_lossy();
        if !is_win_or_posix_absolute(&dir_str) {
            continue;
        }
        for ext in &exts {
            let cand = dir.join(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::fs;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "4210 (my (weird) proc) S 100 4210 4210 0 -1 4194304 12 0 0 0 1 0 0 0 20 0 1 0 987654321 12345 10";
        assert_eq!(parse_proc_stat_ppid_and_starttime(line), Some((100, 987654321)));
        assert_eq!(parse_proc_stat_starttime(line), Some(987654321));
        assert_eq!(parse_proc_stat_starttime("malformed"), None);
    }

    #[test]
    fn proc_net_listeners_accepts_own_loopback_and_rejects_wildcard_or_foreign() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let mine: HashSet<u64> = [55501, 55502].into_iter().collect();

        // 8080 = 0x1F90
        let ok4 = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(check_proc_net_listeners(&ok4, header, 8080, &mine));

        let ok6 = format!(
            "{header}   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(check_proc_net_listeners(header, &ok6, 8080, &mine));

        // 0.0.0.0:8080 거부
        let wild4 = format!("{header}   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&wild4, header, 8080, &mine));

        // :::8080 거부
        let wild6 = format!(
            "{header}   0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(!check_proc_net_listeners(header, &wild6, 8080, &mine));

        // 외부 inode 거부
        let foreign = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 99999 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&foreign, header, 8080, &mine));

        // 일치 포트 없음 거부
        assert!(!check_proc_net_listeners(&ok4, header, 9090, &mine));
    }

    #[test]
    fn windows_ip_port_listeners_and_verbatim_paths() {
        assert!(check_ip_port_listeners(&[("127.0.0.1", 8080, 101), ("::1", 8080, 102)], 8080, &[101, 102]));
        assert!(!check_ip_port_listeners(&[("0.0.0.0", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("::", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("127.0.0.1", 8080, 999)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[], 8080, &[101]));

        assert_eq!(strip_win_verbatim(r"\\?\C:\Users\dev\repo"), r"C:\Users\dev\repo");
        assert_eq!(strip_win_verbatim(r"\\?\UNC\srv\share\sub"), r"\\srv\share\sub");
        assert_eq!(strip_win_verbatim(r"C:\plain\path"), r"C:\plain\path");
    }

    #[test]
    fn resolve_safe_windows_binary_blocks_cwd_hijack() {
        let d = TempDir::new("win-bin");
        let trusted = d.join("trusted");
        let rel_dir = PathBuf::from(".");
        fs::create_dir_all(&trusted).unwrap();
        fs::write(trusted.join("git.exe"), b"ok").unwrap();

        // 상대 디렉터리(`.`)만 있으면 찾지 못하고, 절대 디렉터리에서만 `.exe`를 찾는다.
        assert_eq!(resolve_safe_windows_binary("git", std::slice::from_ref(&rel_dir), &[".exe", ".cmd"]), None);
        assert_eq!(resolve_safe_windows_binary(r".\git.exe", std::slice::from_ref(&trusted), &[".exe"]), None);
        assert_eq!(resolve_safe_windows_binary("git", &[rel_dir, trusted.clone()], &[".exe", ".cmd"]), Some(trusted.join("git.exe")));
        assert_eq!(resolve_safe_windows_binary(trusted.join("git.exe").to_str().unwrap(), &[], &[".exe"]), Some(trusted.join("git.exe")));
    }

    #[test]
    fn parse_linux_meminfo_and_cgroup_clamp() {
        let meminfo = "\
MemTotal:       67108864 kB
MemFree:        10485760 kB
MemAvailable:   41943040 kB
Buffers:          524288 kB
Cached:          8388608 kB
";
        let (host_total, host_avail) = parse_linux_meminfo(meminfo);
        assert_eq!(host_total, 64 * GIB);
        assert_eq!(host_avail, Some(40 * GIB));

        // cgroup v2 8 GiB limit clamps 64 GiB host; clean file cache (2 GiB) is subtracted from current (5 GiB).
        let (cg_lim, cg_avail) = parse_cgroup_memory_limit(
            Some(&format!("{}\n", 8 * GIB)),
            Some("max\n"),
            Some(&format!("{}\n", 5 * GIB)),
            Some(&format!("anon {}\ninactive_file {}\n", 3 * GIB, 2 * GIB)),
            None,
            None,
            None,
        );
        assert_eq!(cg_lim, Some(8 * GIB));
        assert_eq!(cg_avail, Some(5 * GIB));
        let (clamped_total, clamped_avail) = apply_cgroup_memory_clamp(host_total, host_avail, cg_lim, cg_avail);
        assert_eq!(clamped_total, 8 * GIB);
        assert_eq!(clamped_avail, Some(5 * GIB));

        // cgroup v1 finite limit clamps when v2 is absent/unlimited.
        let (v1_lim, v1_avail) = parse_cgroup_memory_limit(
            Some("max\n"),
            Some("max\n"),
            None,
            None,
            Some(&format!("{}\n", 12 * GIB)),
            Some(&format!("{}\n", 6 * GIB)),
            Some(&format!("total_inactive_file {}\n", 2 * GIB)),
        );
        assert_eq!(v1_lim, Some(12 * GIB));
        assert_eq!(v1_avail, Some(8 * GIB));

        // Linux /proc/cpuinfo parser counts distinct physical/core pairs and logical processors.
        let cpuinfo = "\
processor\t: 0
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 0
cpu cores\t: 2
processor\t: 1
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 0
cpu cores\t: 2
processor\t: 2
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 1
cpu cores\t: 2
processor\t: 3
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 1
cpu cores\t: 2
";
        let (brand, phys, log) = parse_linux_cpuinfo(cpuinfo);
        assert_eq!(brand, "AMD Ryzen AI Max+ 395");
        assert_eq!((phys, log), (2, 4));
    }

    #[test]
    fn parse_linux_amd_sysfs_apu_dedup() {
        let kfd_props = "cpu_cores_count 16\nsimd_count 80\ndrm_render_minor 128\n";
        assert_eq!(parse_kfd_node_properties(kfd_props), (16, 80, 128));

        let apu =
            parse_amd_drm_gpu("AMD Radeon 8060S Graphics", Some(&format!("{}\n", 4 * GIB)), Some(&format!("{}\n", GIB)), Some(&format!("{}\n", 32 * GIB)), true, 64 * GIB).unwrap();
        assert_eq!(apu.vendor, GpuVendor::Amd);
        assert_eq!(apu.topology, MemoryTopology::Unified);
        assert_eq!(apu.dedicated_carveout_bytes, Some(4 * GIB));

        let hw = HardwareProfile {
            cpu_brand: "AMD Ryzen AI Max+ 395".into(),
            physical_cores: 16,
            logical_cores: 32,
            ram_total_bytes: 64 * GIB,
            ram_available_bytes: Some(50 * GIB),
            pagefile_bytes: None,
            gpus: vec![apu],
        };
        let rec = recommend_local_tier(&hw);
        // Must use 64 GiB unified RAM (70% = 44.8 GiB), never 64 + 4 or 64 + 32!
        assert!(rec.effective_budget_bytes < 48 * GIB, "double-counted APU memory: {}", rec.effective_budget_bytes);
        assert!(rec.advisories.iter().any(|a| a.contains("카브아웃") || a.contains("이중")), "{:?}", rec.advisories);

        let dgpu =
            parse_amd_drm_gpu("AMD Radeon RX 7900 XTX", Some(&format!("{}\n", 24 * GIB)), Some(&format!("{}\n", 2 * GIB)), Some(&format!("{}\n", 16 * GIB)), false, 32 * GIB)
                .unwrap();
        assert_eq!(dgpu.topology, MemoryTopology::Discrete);
        assert_eq!(dgpu.dedicated_carveout_bytes, None);
        assert_eq!(dgpu.vram_total_bytes, 24 * GIB);
        assert_eq!(dgpu.vram_free_bytes, Some(22 * GIB));
    }

    #[test]
    fn parse_macos_sp_displays_and_nvidia_csv() {
        let json = r#"{
            "SPDisplaysDataType": [
                {
                    "sppci_model": "AMD Radeon Pro 5500M",
                    "spdisplays_vendor": "sppci_vendor_amd",
                    "spdisplays_vram": "8 GB"
                },
                {
                    "sppci_model": "Intel UHD Graphics 630",
                    "spdisplays_vendor": "sppci_vendor_intel",
                    "spdisplays_vram_shared": "1536 MB"
                }
            ]
        }"#;
        let gpus = parse_macos_sp_displays_json(json);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].vendor, GpuVendor::Amd);
        assert_eq!(gpus[0].topology, MemoryTopology::Discrete);
        assert_eq!(gpus[0].vram_total_bytes, 8 * GIB);
        assert_eq!(gpus[1].vendor, GpuVendor::Intel);
        assert_eq!(gpus[1].topology, MemoryTopology::Unified);
        assert_eq!(gpus[1].vram_total_bytes, 1536 * MIB);

        let nv = parse_nvidia_smi_csv("NVIDIA GeForce RTX 4090, 24564, 22100\n");
        assert_eq!(nv.len(), 1);
        assert_eq!(nv[0].vendor, GpuVendor::Nvidia);
        assert_eq!(nv[0].topology, MemoryTopology::Discrete);
        assert_eq!(nv[0].vram_total_bytes, 24564 * MIB);
        assert_eq!(nv[0].vram_free_bytes, Some(22100 * MIB));
    }

    #[test]
    fn decode_windows_reg_vram_qword_over_4gib() {
        let vram_24g: u64 = 24 * GIB;
        assert_eq!(decode_reg_vram_qword(&vram_24g.to_le_bytes()), Some(vram_24g));
        let vram_12g: u64 = 12 * GIB;
        assert_eq!(decode_reg_vram_qword(&vram_12g.to_le_bytes()), Some(vram_12g));
        let dword_2g: u32 = 2 * (GIB as u32);
        assert_eq!(decode_reg_vram_qword(&dword_2g.to_le_bytes()), Some(2 * GIB));
        assert_eq!(decode_reg_vram_qword(&0u64.to_le_bytes()), None);
        assert_eq!(decode_reg_vram_qword(&[1, 2, 3]), None);
    }

    #[test]
    fn recommend_local_tier_across_unified_discrete_and_low_pagefile() {
        let apple_gpu = |ram: u64| GpuDevice {
            name: "Apple Silicon".into(),
            vendor: GpuVendor::Apple,
            vram_total_bytes: ram * 3 / 4,
            vram_free_bytes: None,
            dedicated_carveout_bytes: None,
            topology: MemoryTopology::Unified,
        };
        let hw_8g = HardwareProfile {
            cpu_brand: "Apple M2".into(),
            physical_cores: 8,
            logical_cores: 8,
            ram_total_bytes: 8 * GIB,
            ram_available_bytes: Some(4 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(8 * GIB)],
        };
        let rec_8g = recommend_local_tier(&hw_8g);
        assert_eq!(rec_8g.effective_budget_bytes, GIB);
        assert!(rec_8g.label.contains("3B") || rec_8g.label.contains("4B"), "{}", rec_8g.label);
        assert!(!rec_8g.advisories.is_empty());

        let hw_24g = HardwareProfile {
            cpu_brand: "Apple M4 Pro".into(),
            physical_cores: 12,
            logical_cores: 12,
            ram_total_bytes: 24 * GIB,
            ram_available_bytes: Some(18 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(24 * GIB)],
        };
        let rec_24g = recommend_local_tier(&hw_24g);
        assert_eq!(rec_24g.effective_budget_bytes, 17 * GIB);
        assert!(rec_24g.label.contains("14B–32B"), "{}", rec_24g.label);

        let hw_64g = HardwareProfile {
            cpu_brand: "Apple M3 Max".into(),
            physical_cores: 16,
            logical_cores: 16,
            ram_total_bytes: 64 * GIB,
            ram_available_bytes: Some(48 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(64 * GIB)],
        };
        let rec_64g = recommend_local_tier(&hw_64g);
        // 64 GiB * 0.70 = 44.8 GiB (tighter than 75% Apple cap of 48 GiB).
        assert_eq!(rec_64g.effective_budget_bytes, 64 * GIB - (64 * GIB * 3 / 10));
        assert!(rec_64g.label.contains("32B Q4–Q6"), "{}", rec_64g.label);

        let hw_128g = HardwareProfile {
            cpu_brand: "Apple M4 Max".into(),
            physical_cores: 16,
            logical_cores: 16,
            ram_total_bytes: 128 * GIB,
            ram_available_bytes: Some(100 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(128 * GIB)],
        };
        let rec_128g = recommend_local_tier(&hw_128g);
        assert!(rec_128g.label.contains("70B+"), "{}", rec_128g.label);

        let hw_rtx_low_pf = HardwareProfile {
            cpu_brand: "Intel Core i9".into(),
            physical_cores: 16,
            logical_cores: 24,
            ram_total_bytes: 32 * GIB,
            ram_available_bytes: Some(24 * GIB),
            pagefile_bytes: Some(2 * GIB),
            gpus: vec![GpuDevice {
                name: "NVIDIA GeForce RTX 4090".into(),
                vendor: GpuVendor::Nvidia,
                vram_total_bytes: 24 * GIB,
                vram_free_bytes: Some(23 * GIB),
                dedicated_carveout_bytes: None,
                topology: MemoryTopology::Discrete,
            }],
        };
        let rec_rtx = recommend_local_tier(&hw_rtx_low_pf);
        assert!(rec_rtx.effective_budget_bytes > 20 * GIB && rec_rtx.effective_budget_bytes <= 24 * GIB);
        assert!(rec_rtx.label.contains("14B–32B"), "{}", rec_rtx.label);
        assert!(rec_rtx.advisories.iter().any(|a| a.contains("페이지파일") && a.contains("4 GiB")), "{:?}", rec_rtx.advisories);
    }

    #[test]
    fn windows_reg_igpu_uses_unified_ram_tier_and_cgroup_subpath_parses() {
        let uhd = classify_windows_reg_gpu("Intel(R) UHD Graphics 630", GpuVendor::Intel, 512 * MIB);
        assert_eq!(uhd.topology, MemoryTopology::Unified);
        assert_eq!(uhd.vram_total_bytes, 0);
        assert_eq!(uhd.dedicated_carveout_bytes, Some(512 * MIB));

        let hw_win_igpu = HardwareProfile {
            cpu_brand: "Intel Core i7-1365U".into(),
            physical_cores: 10,
            logical_cores: 12,
            ram_total_bytes: 32 * GIB,
            ram_available_bytes: Some(24 * GIB),
            pagefile_bytes: Some(8 * GIB),
            gpus: vec![uhd],
        };
        let rec = recommend_local_tier(&hw_win_igpu);
        assert_eq!(rec.effective_budget_bytes, 25 * GIB);
        assert!(rec.label.contains("14B–32B"), "Intel iGPU must use system RAM tier, got {}", rec.label);
        assert!(!rec.label.contains("3B–4B"), "Intel iGPU wrongly hit discrete <=3B-4B tier: {}", rec.label);

        let iris = classify_windows_reg_gpu("Intel(R) Iris(R) Xe Graphics", GpuVendor::Intel, GIB);
        assert_eq!((iris.topology, iris.vram_total_bytes, iris.dedicated_carveout_bytes), (MemoryTopology::Unified, 0, Some(GIB)));
        let arc_igpu = classify_windows_reg_gpu("Intel(R) Arc(TM) Graphics", GpuVendor::Intel, 512 * MIB);
        assert_eq!((arc_igpu.topology, arc_igpu.vram_total_bytes), (MemoryTopology::Unified, 0));
        let arc_dgpu = classify_windows_reg_gpu("Intel(R) Arc(TM) A750", GpuVendor::Intel, 8 * GIB);
        assert_eq!((arc_dgpu.topology, arc_dgpu.vram_total_bytes, arc_dgpu.dedicated_carveout_bytes), (MemoryTopology::Discrete, 8 * GIB, None));
        let amd_apu = classify_windows_reg_gpu("AMD Radeon(TM) Graphics", GpuVendor::Amd, 512 * MIB);
        assert_eq!((amd_apu.topology, amd_apu.vram_total_bytes, amd_apu.dedicated_carveout_bytes), (MemoryTopology::Unified, 0, Some(512 * MIB)));
        let amd_apu_2g = classify_windows_reg_gpu("AMD Radeon Graphics", GpuVendor::Amd, 2 * GIB);
        assert_eq!((amd_apu_2g.topology, amd_apu_2g.vram_total_bytes), (MemoryTopology::Unified, 0));
        let amd_rx550 = classify_windows_reg_gpu("AMD Radeon RX 550", GpuVendor::Amd, 2 * GIB);
        assert_eq!((amd_rx550.topology, amd_rx550.vram_total_bytes), (MemoryTopology::Discrete, 2 * GIB));
        let nv_dgpu = classify_windows_reg_gpu("NVIDIA GeForce RTX 4090", GpuVendor::Nvidia, 24 * GIB);
        assert_eq!((nv_dgpu.topology, nv_dgpu.vram_total_bytes), (MemoryTopology::Discrete, 24 * GIB));

        // Non-finite / non-positive size labels must be rejected cleanly.
        assert_eq!(parse_size_label_bytes("NaN GB"), None);
        assert_eq!(parse_size_label_bytes("inf GB"), None);
        assert_eq!(parse_size_label_bytes("-4 GB"), None);

        // /proc/self/cgroup relative subpath extraction (v2 & v1 memory, rejecting root & traversal).
        assert_eq!(parse_proc_self_cgroup("0::/kubepods/burstable/pod1/c1\n"), (Some("kubepods/burstable/pod1/c1".into()), None));
        assert_eq!(parse_proc_self_cgroup("0::/\n"), (None, None));
        assert_eq!(parse_proc_self_cgroup("10:cpu,memory:/docker/abc123\n7:memory_extra:/skip\n"), (None, Some("docker/abc123".into())));
        assert_eq!(parse_proc_self_cgroup("0::/../../etc\n8:memory:/../escape\n"), (None, None));
    }
}
