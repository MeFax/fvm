# fvm: Mimari ve Yol Haritası

> Taslak v0.2 · 2026-12-02 · Soru-cevapla netleşen kararlar işlendi

## 0. Özet

**fvm**, tek komutla saniyenin altında açılan, gerçek donanım izolasyonlu Linux sanal makineleri
sağlayan bir CLI'dır. Odak: **pentest, güvenilmeyen programı analiz etme ve VDS gibi tam VM.**
AI agent desteği güçlü ama ikinci sırada.

### Verilen kararlar

| Konu | Karar |
|---|---|
| İsim | Çalışma adı **fvm**. İleride değişebilir; ad kodda tek yerde tutulur (bkz. §16) |
| Alan adı | Şimdilik yok. Gerekirse `fastvm.matide.com` alt alan adı |
| Depolar | MeFax hesabında, **private**: `fvm`, `fvm-images`, `fvm-web`. İleride Matide'ye taşınabilir |
| Lisans | Public yapılınca karar verilecek |
| Dil | **Rust** (2024 edition) |
| Odak | Pentest + analiz + tam VM (gerçek ağ kartı, systemd, VDS gibi kalıcı makine) |
| Host, ilk sürüm | **Linux**: Ubuntu / Debian / Fedora, Arch / Omarchy |
| Host, sonraki faz | **Windows 11** (HCS). Windows 10 desteklenmeyecek |
| Misafir | Sadece Linux. Windows misafir planda yok |
| GUI (VM içinde grafik) | Planda yok; temel buna kapı kapatmayacak şekilde kurulur |
| Resmi imajlar, ilk sürüm | Ubuntu 24.04 / 26.04, Debian 13, Fedora, Arch, Alpine |
| Varsayılan ağ | İnternet açık, host ve yerel ağ kapalı |
| Bridge ağ (pentest, LAN) | İkinci faz |
| Web sitesi | Sadece İngilizce; iii.rocks'un görsel dilinde, kendi kimliğimizle |
| Telemetri | Yok. Hesap yok, bulut bağımlılığı yok |

---

## 1. Kapsam

**Yapıyoruz:** Linux misafir VM'ler; önce Linux host, sonra Windows 11 host; geçici / kalıcı /
gerektiğinde açılan VM'ler; resmi ve topluluk imajları; snapshot; ağ izolasyonu; analiz araçları;
AI agent kullanımı.

**Yapmıyoruz:** Windows misafir, VM içinde GUI, macOS host (mimari engel olmaz), bulut yönetimi.

**Neden konteyner değil?** Çekirdek host ile paylaşılır; güvenilmeyen kod için bir kernel açığı yeter.

**Neden WSL değil?** Tüm WSL dağıtımları tek VM'i paylaşır ve varsayılan olarak C:\ sürücüsüne erişir.

---

## 2. Rakipler ve çıkardığımız dersler

| Proje | Durum | Bizim için anlamı |
|---|---|---|
| [smolvm](https://github.com/smol-machines/smolvm) | Rust, Apache-2.0, ~7,3 bin yıldız, libkrun, Linux/macOS/Windows (WHP), neredeyse günlük sürüm | Doğrudan rakip, AI agent sandbox odaklı |
| [microsandbox](https://github.com/superradcompany/microsandbox) | Rust, Apache-2.0, ~9,3 bin yıldız, libkrun, Windows (WHP), MCP + skill + SDK | Doğrudan rakip, AI agent sandbox odaklı |
| Docker Sandboxes (`sbx`) | Kapalı kaynak, Docker hesabı ister | Agent sandbox |
| [Multipass](https://github.com/canonical/multipass) | C++, 1.17'de Windows'ta HCS'ye geçti (Home dahil) | HCS'nin Home'da çalıştığının kanıtı; ama VM'leri tam boot, yavaş |
| [Lima](https://github.com/lima-vm/lima) | Go, CNCF; v2 harici gRPC sürücüleri; v2.3 deneysel HCS sürücüsü | Sabit HCN alt ağı yüzünden Windows'ta tek VM çalışıyor: bu hatayı yapmayacağız |
| [tuananh/fastvm](https://github.com/tuananh/fastvm) | Go, 3 haftalık, tek yazar, lisanssız, root gerektiriyor, sadece Linux | Fikir benzer, olgunluk düşük |
| Weave Ignite | Firecracker + OCI, 2023'te arşivlendi | Tek backend, root zorunluluğu ve dar odak projeyi bitirdi |

**Ayrıştığımız yer:** libkrun tabanlı rakiplerin ağında VM'de gerçek ağ kartı yok (`eth0` yok,
ICMP yok); nmap gibi araçlar düzgün çalışmaz, systemd'li kalıcı makineler hedef değil. fvm gerçek
NIC, systemd, Cloud Hypervisor / HCS, `diff` + pcap analiz araçları ve terminal kalitesiyle ayrışır.

**Benimsediğimiz dersler:**

1. **Agent PID 1 olarak initramfs'te** (tuananh/fastvm): agent sürümü imajdan bağımsız, shell'siz imajlarda da çalışır.
2. **Açılış ayarları çekirdek komut satırında, ağ kurulumu agent'ta netlink ile:** DHCP ve misafir aracı gerekmez. Sırlar komut satırına asla konmaz.
3. **Yeni VM = hazır şablondan dönüş** (E2B, smolvm): imaj ilk çekildiğinde bir kez açılıp snapshot'ı alınır; sonraki VM'ler buradan milisaniyeler içinde döner.
4. **Agent protokolü baştan sınırlı ve sürümlü:** akış kontrolü (microsandbox'ta sınırsız tampon host belleğini patlatmış), gerçek çıkış kodu (tuananh'ta her hata 1), sürüm el sıkışması, VM çalışırken agent güncelleme (E2B envd).
5. **Çatallamada kimlik hijyeni:** virtio-rng, RNG reseed, saat düzeltme, yeni machine-id (smolvm #1079: kopyalar eski saatte kalmış).
6. **OCI katmanları asla NTFS'e açılmaz:** `:` içeren adlar ve büyük/küçük harf çakışmaları bozuluyor (smolvm). Dönüşüm tar akışından doğrudan ya da Linux tarafında yapılır.
7. **Windows'ta exe imzalama şart:** Smart App Control imzasız exe'yi engelliyor (microsandbox #2150).
8. **Benchmark dürüst olmalı:** süre ölçümü, devam ettikten sonraki ilk `exec`'i de kapsamalı (tuananh'ın ölçümü bunu dışarıda bırakıyor).

---

## 3. Kullanıcı deneyimi (CLI taslağı)

```sh
# Geçici: aç, içine gir, çıkınca silinsin
fvm run ubuntu:24.04

# Şüpheli program: ağ yok, klasör salt okunur, 30 dk sonra kendini silsin
fvm run --rm --net none --ttl 30m -v ./indirilen:/mnt:ro ubuntu:24.04

# Kalıcı, VDS gibi
fvm run -d --name lab --cpus 4 --mem 8G debian:13
fvm shell lab                 # imajın varsayılan kullanıcısı (host kullanıcı adın, sudo'lu)
fvm shell --root lab          # root
fvm exec lab -- apt update
fvm cp ./dosya lab:/root/
fvm port lab 8080:80

# Yönetim
fvm ls | fvm stop lab | fvm start lab | fvm rm lab
fvm set lab --mem 16G

# Analiz
fvm diff lab                  # imaja göre eklenen/değişen/silinen dosyalar
fvm snapshot lab temiz ; fvm restore lab temiz ; fvm fork lab lab2
fvm net capture lab -o trafik.pcap
fvm logs lab

# İmajlar
fvm images | fvm pull alpine | fvm search pentest
fvm build -t ghcr.io/ali/pentest:1 .     # Dockerfile'dan VM imajı
fvm push ghcr.io/ali/pentest:1

# Bakım
fvm doctor | fvm self update | fvm ssh-config
```

**Normal kullanıcı / root:**

- Host'ta günlük kullanımda `sudo` gerekmez. Yetki yalnız kurulumda bir kez gerekir (`kvm` grubu).
- Misafirde varsayılan giriş, host kullanıcı adınla oluşturulan şifresiz `sudo`'lu kullanıcıdır.
  VDS alışkanlığı olan için `fvm shell --root` ya da kalıcı olarak `fvm config set login root`.

---

## 4. Mimari

```
              ┌──────────────────────── Host (Linux; sonra Windows) ───────────────────┐
  kullanıcı   │                                                                        │
  AI agent ──►│  fvm (CLI) ── gRPC: unix socket / named pipe ──►  fvmd (daemon)        │
  eklenti     │                                                     │                  │
              │        ┌──────────────┬───────────────┬─────────────┼──────────────┐   │
              │        ▼              ▼               ▼             ▼              ▼   │
              │   ImageStore     NetworkBackend     Driver       Policies       Events │
              │   (OCI, erofs)   (pasta/gvproxy)    (CH / HCS)   (TTL, idle)   (NDJSON) │
              └─────────────────────────────────────┬──────────────────────────────────┘
                                                    │ KVM / Hyper-V
              ┌───────────────────────── Guest VM ──▼──────────────────────────────────┐
              │ fvm çekirdeği → fvm-agent (PID 1, initramfs) → overlayfs kök (erofs+rw)  │
              │ agent: exec/PTY, cp, port, diff, metrics ◄── vsock / hvsock (gRPC)       │
              └──────────────────────────────────────────────────────────────────────────┘
```

**Neden daemon?** VM'lerin bir sahibi olmalı: yaşam döngüsü, ağ yardımcıları, TTL/boşta durdurma,
şablon havuzu, olay akışı. Windows'ta HCS yönetici yetkisi istediği için ayrıcalıklı servis zaten
şart (WSL de böyle çalışıyor). Linux'ta da aynı mimariyi kullanırız; iki ayrı yapı tekrar eden kod demek.

- Linux: `fvmd` kullanıcı servisi (systemd `--user`) ya da CLI ilk kullanımda başlatır. Root değil.
- Windows (Faz 2): Windows servisi; named pipe ACL'i; her VM'in sahibi çağıranın SID'i.
- `fvmd` çökerse VM'ler ölmez: Cloud Hypervisor süreçleri ayrıdır; `fvmd` yeniden başlayınca durum
  dizininden tekrar bağlanır. (HCS'de `ShouldTerminateOnLastHandleClosed=false` ve kimlikle yeniden açma.)
- CLI ve ileride GUI aynı gRPC API'yi kullanır. Tek sözleşme: `proto/`. Eklentiler ve Python/TypeScript SDK'ları ise CLI'ı `--json` ile çalıştırır: daemon API'si sürümler arasında değişebilir, CLI'ın JSON çıktısı sabit bir arayüzdür.

---

## 5. Teknoloji yığını

| Katman | Seçim | Gerekçe |
|---|---|---|
| Dil | Rust 2024 | Hipervizör ekosistemi Rust; resmi `windows` crate'i HCS bağlamalarını içerir; agent küçük ve statik |
| CLI | `clap`, `crossterm`, `indicatif`, `miette` | Alt komutlar, ham terminal + resize, ilerleme, ipuçlu hatalar |
| Async | `tokio` | Standart |
| RPC | gRPC: `tonic` + `prost` | Tipli sözleşme; HTTP/2 akış kontrolü (ders 4) bedava gelir; diğer dillerde SDK üretilebilir |
| Linux VMM | Cloud Hypervisor (statik binary, sabit sürüm) | Doğrudan kernel boot, virtio-fs, vsock, snapshot/restore, hotplug, balloon, seccomp; root gerektirmez |
| Windows VMM (Faz 2) | HCS (`computecore.dll`) | WSL2, Docker ve Multipass'ın kullandığı API; Home'da da çalışıyor |
| Misafir çekirdek | Faz 0'da Cloud Hypervisor'ın hazır çekirdeği, sonra kendi LTS derlememiz | virtio + Hyper-V VMBus tek çekirdekte; `tun`/`wireguard` (VPN'li lablar için) dahil |
| Misafir agent | Rust, musl statik, PID 1 | cloud-init yerine geçer |
| İmaj | OCI artifact, `oci-client`, erofs + overlayfs | Her registry'de çalışır; taban paylaşılır |
| İmza | Sigstore / cosign | Güvenlik aracı olarak tedarik zinciri güveni |
| Ağ | pasta (Linux), gvproxy over hvsock (Windows) | Root/admin gerektirmez; port yönlendirme ve pcap var |
| Paylaşılan klasör | virtio-fs (Linux), Plan9 (Windows) | Varsayılan kapalı |
| Log / ayar | `tracing`, TOML | Yapılandırılmış log; okunabilir ayar |
| Test / kalite | `cargo-nextest`, `insta`, `clippy -D warnings`, `cargo-deny` | e2e gerçek VM ile, KVM'li CI'da |
| Sürüm | `dist` (cargo-dist), GitHub Actions, `git-cliff` | Çapraz derleme, checksum, changelog |

---

## 6. Hipervizör katmanı

Çekirdek (`fvm-core`) platform bilmez; her hipervizör bir `Driver` trait'ini uygular:

```rust
#[async_trait]
pub trait Driver: Send + Sync {
    fn capabilities(&self) -> Capabilities; // snapshot, hotplug, virtiofs, bridge...
    async fn create(&self, spec: &VmSpec) -> Result<VmHandle>;
    async fn start(&self, vm: &VmHandle) -> Result<()>;
    async fn stop(&self, vm: &VmHandle, mode: StopMode) -> Result<()>;
    async fn snapshot(&self, vm: &VmHandle, to: &SnapshotTarget) -> Result<()>;
    async fn restore(&self, from: &SnapshotSource) -> Result<VmHandle>;
    async fn resize(&self, vm: &VmHandle, res: &Resources) -> Result<()>;
    async fn agent_channel(&self, vm: &VmHandle) -> Result<AgentStream>;
}
```

- `fvm-driver-chv`: Cloud Hypervisor'ı alt süreç olarak başlatır, REST API'si (unix socket) ile
  yönetir. vsock'a `CONNECT <port>` el sıkışmalı unix socket üzerinden bağlanır.
- `fvm-driver-hcs` (Faz 2): HCS notları:
  - Şema 2.2 kullanılır (`LinuxKernelDirect` 2.2'de geliyor).
  - hvsock için registry kaydı gerekmez. VM belgesindeki SDDL'lere SYSTEM ve kullanıcının SID'i eklenir.
  - Dinleyiciler `Create` sonrası (RuntimeId belli olunca) ve `Start` öncesi bağlanır.
  - Plan9 cihazı varken Save yapılamaz; paylaşımlar sonradan hot-add edilir.
  - Her diske `HcsGrantVmAccess`; bellek çift MB.
  - `fvmd` dosya ve paylaşım işlemlerinde kullanıcıyı taklit eder (impersonation).
  - Ağ için HCN yönetici ister, bu yüzden gvproxy over hvsock kullanılır.
- `#[cfg(target_os)]` yalnız sürücü ve transport crate'lerinde bulunur, iş mantığına dağılmaz.

---

## 7. Misafir: çekirdek + fvm-agent

Açılış akışı (hedef: Linux'ta 1 saniyenin altında shell):

1. Hipervizör çekirdeği ve initramfs'i doğrudan yükler (BIOS/GRUB yok).
2. Ağ, hostname, saat gibi gizli olmayan ayarlar çekirdek komut satırıyla gelir.
3. `fvm-agent` PID 1 olarak başlar:
   - Taban imaj diskini (erofs, salt okunur) ve VM'e özel yazılabilir diski bağlar, overlayfs kurar.
   - Ağı netlink ile kurar.
   - Kullanıcıyı, SSH anahtarını ve paylaşımları ayarlar.
   - Sırlar ve SSH anahtarları komut satırından değil, bağlantı kurulduktan sonra host'tan gelir.
4. İmajda systemd varsa ve mod `full` ise agent `/sbin/init`'i başlatır (VDS gibi tam sistem); yoksa
   PID 1 olarak kalır ve öksüz süreçleri biçer (hızlı mod; her Docker imajıyla çalışır).
5. Agent, vsock üzerinden gRPC servis eder.

**Agent API:**

- `Hello`: protokol sürümü ve yetenekler. Uyumsuzlukta host net bir hata verir.
- `Exec`:
  - PTY'li ya da PTY'siz; stdin/stdout/stderr ayrı akışlar.
  - Gerçek çıkış kodu ve sinyal bilgisi döner.
  - Tamponlar sınırlı; HTTP/2 akış kontrolü sayesinde yavaş okuyan taraf hızlı yazanı frenler.
- `Resize`, `Signal`, `CopyIn` / `CopyOut` (tar akışı), `PortForward`, `Diff`, `Processes`, `Metrics`, `Shutdown`.
- `UpgradeAgent`: yeni agent binary'si gönderilir; agent PID 1'i koruyarak kendini yeniden çalıştırır.
- `Reidentify`: snapshot'tan dönüşte yeni hostname, machine-id, RNG tohumu ve saat.

Yazılabilir katman overlayfs'in `upper` dizini olduğu için `fvm diff` ucuzdur: programın dosya
sisteminde yaptığı her değişiklik orada durur.

GUI'ye kapı açık: agent API'sine ileride bir görüntü kanalı (ör. waypipe) eklenebilir; çekirdek
config'inde gerekli sürücüler açılabilir. Şimdilik hiçbir şey yapılmaz.

---

## 8. İmaj sistemi

```sh
fvm run ubuntu:24.04                      # resmi kütüphane
fvm run ghcr.io/ali/kali-tools:latest     # herhangi bir OCI registry
fvm run docker://kalilinux/kali-rolling   # Docker imajından dönüşüm
fvm source add pentest ghcr.io/ali/fvm    # topluluk kaynağı
fvm run pentest/kali-full
```

- **Resmi kütüphane (ilk sürüm):** Ubuntu 24.04 / 26.04, Debian 13, Fedora, Arch, Alpine. x86_64
  önce, arm64 sonra. CI'da üretilir, cosign ile imzalanır.
- **Kali ve pentest imajları:** topluluk kaynağı ya da sonraki fazda resmi imaj. `docker://` ile
  Kali'nin Docker imajı ilk günden kullanılabilir.
- **Dönüşüm:** OCI katmanları NTFS'e açılmaz. erofs, tar akışından doğrudan üretilir (Rust) ya da
  CI'da / Linux tarafında `mkfs.erofs` ile. Önbellek anahtarı = imaj digest'i + format sürümü (deterministik).
- **Kendi imajın:** Dockerfile + `LABEL net.fastvm.*` ayarları; `fvm build` geçici bir builder VM
  içinde BuildKit çalıştırır, host'ta Docker gerekmez.
- **Güven politikası:** resmi imajlar imzasızsa reddedilir; topluluk imajlarında uyarı.

---

## 9. Ağ

| Mod | İnternet | Host ve LAN | Faz | Kullanım |
|---|---|---|---|---|
| `nat` (varsayılan) | var | kapalı | 1 | Günlük kullanım, VPN'li lablar (HTB/THM) |
| `none` | yok | yok | 1 | Şüpheli program, malware analizi |
| `open` | var | açık | 1 | Geliştirme |
| `bridge` | var | VM LAN'da gerçek cihaz | 2 | Pentest: ARP taraması, LAN'a ham paket. Bir kerelik root kurulumu |

- Politika her zaman host tarafında uygulanır; misafirdeki root güvenlik duvarını değiştirse de etkisi olmaz.
- `nat` modunda host'un localhost servislerine erişim kapalı.
- `fvm net capture` ile pcap (pasta ve gvproxy destekliyor).
- Sonraki faz: alan adı bazlı çıkış izin listesi ve gerekirse kendi Rust ağ yığınımız (`smoltcp`).

---

## 10. Terminal deneyimi (eski projedeki sorunlar)

| Eski sorun | Kök neden | fvm'deki çözüm |
|---|---|---|
| Yazılar kayıyor | Seri konsol (ttyS0) ya da PTY'siz pipe | Agent misafirde gerçek PTY açar; seri konsol yalnız boot logu için |
| htop/vim ekran boyutunu bilmiyor | Boyut ve resize olayı iletilmiyordu | Başlangıçta `cols/rows`; resize olayı agent'a gider, agent `TIOCSWINSZ` uygular |
| Renk yok | `TERM`/`COLORTERM` aktarılmıyor, Windows'ta VT modu kapalı | Host'un `TERM`'i ve `COLORTERM=truecolor`; Windows'ta VT işleme; imajlarda terminfo |
| Ok ve Ctrl tuşları bozuk | Girdi VT dizilerine çevrilmiyor | Ham mod + VT girdi modu (crossterm) |
| Yavaşlık | Seri port, satır tamponlama, SSH şifreleme | vsock üzerinde tamponsuz ham bayt akışı |
| Türkçe karakterler | Locale / kod sayfası | `LANG=C.UTF-8`, Windows'ta UTF-8 kod sayfası |

Ek olarak:

- Bağlantıyı koparmak için kaçış tuşu (ör. `Ctrl+]`).
- Sonraki fazda tmux gibi kalıcı oturumlar (`fvm attach`).
- Bayt akışı şeffaf olduğu için fare ve OSC 52 pano kendiliğinden çalışır.
- `fvm ssh-config` ile VS Code Remote-SSH, scp, rsync ve ansible de bağlanabilir.

---

## 11. Yaşam döngüsü ve "dinamik" olması

| Tür | Nasıl |
|---|---|
| Geçici | `--rm`, `--ttl 2h` |
| Kalıcı | `-d --name lab`, `--restart always` |
| Gerektiğinde açılan | `--idle-stop 30m`: boşta kalınca durur; `fvm shell` ile kaldığı yerden devam eder |

**Dinamik kaynaklar:**

- Kullanılmayan RAM host'a geri verilir.
- CPU ve RAM çalışırken değiştirilebilir (`fvm set`).
- Diskler seyrek (sparse) büyür; taban imaj tüm VM'ler arasında paylaşılır.

**Hız hedefleri** (CI'da regresyon testi olacak; ölçüm ilk `exec` dahil):

- İmaj önbellekteyken `fvm run --rm alpine -- echo hi`: Linux'ta < 1 sn.
- Şablondan açılış ve snapshot'tan devam: Linux'ta < 200 ms.

---

## 12. Güvenlik modeli

- Sınır donanımdadır (KVM / Hyper-V). Cloud Hypervisor seccomp filtreleriyle ve kullanıcı yetkisiyle çalışır.
- Varsayılanlar güvenli: paylaşım yok, pano yok, ağ `nat` (host/LAN kapalı).
- **Agent'a güvenilmez:**
  - Misafirdeki root agent'ı değiştirebilir; host agent'tan gelen her veriyi güvenilmeyen girdi sayar.
  - Boyut sınırları ve zaman aşımları uygulanır.
  - `fvm cp` çıkarmalarında path traversal ve symlink koruması vardır.
- **Windows servisi (Faz 2):**
  - Dosya, disk ve paylaşım işlemlerinde kullanıcıyı taklit eder.
  - Normal kullanıcı, servis üzerinden kendi erişemeyeceği bir klasörü VM'e bağlayamaz.
- İmajlar digest ile sabitlenir; resmi imajlar imzalıdır.
- Telemetri yok, hesap yok.
- Dürüst not: VM kaçış açıkları nadir ama vardır. En riskli işler için `--net none` ve paylaşımsız.

---

## 13. AI agent desteği (MCP olmadan)

- Her komutta `--json`; şemalar sürümlü ve kararlı. Uzun akışlar NDJSON (`fvm events`, `fvm logs -f`).
- TTY yoksa soru sorulmaz; belgelenmiş çıkış kodları; `--timeout`.
- `fvm exec --json`: `exit_code`, `stdout`, `stderr`, `duration_ms`, `truncated`.
- Unutulan VM kalmaz: `--ttl`, `--label owner=<oturum>`, `fvm rm --label ...`.
- Çalışma alanı modları: sadece bağla (`-v`), dışlamalı eşitle (`.env` host'ta kalır), salt okunur kaynak + VM'de kopya.
- `fvm skill install`: Agent Skills standardında `SKILL.md`.

```sh
id=$(fvm run -d --rm --ttl 30m --net none --json ubuntu:24.04 | jq -r .id)
fvm cp ./supheli.bin "$id":/tmp/
fvm snapshot "$id" temiz
fvm exec --json --timeout 60s "$id" -- /tmp/supheli.bin
fvm diff --json "$id"
fvm restore "$id" temiz
fvm rm "$id"
```

---

## 14. Eklentiler

1. **Harici komutlar (Faz 1):** PATH'teki `fvm-foo` dosyası `fvm foo` olarak çalışır. Eklentiye
   `FVM_SOCKET` ve `FVM_HOME` verilir. Her dilde yazılabilir; ayrı bir eklenti API'si sürdürmeyiz.
2. **Kancalar:** `post_start`, `pre_stop` gibi olaylara komut bağlama; ya da `fvm events` akışını dinleme.
3. **`fvm plugin install`:** topluluk oluşunca bir dizin deposu ile (kubectl'in krew'i gibi).
4. **Sürücü eklentileri:** yeni hipervizörler ayrı süreç olarak, gRPC üzerinden (Lima v2 modeli).

---

## 15. Kurulum ve dağıtım

- Depo private ve alan adı yokken kurulum, GitHub Releases'tan `gh release download` ya da
  `cargo install --git` ile yapılır.
- Alan adı gelince:
  - `curl -fsSL https://<alan-adı>/install.sh | sh`
  - `irm https://<alan-adı>/install.ps1 | iex`
- İlke: **betikler ince, mantık Rust'ta.** Betik indirir, SHA256'yı doğrular ve `fvm setup`'ı çalıştırır.
- **Linux:**
  - `~/.local/bin`'e kurulur, sudo yok.
  - `/dev/kvm` erişimi yoksa tek gereken komut söylenir.
  - systemd kullanıcı servisi ve shell tamamlama kurulur.
- **Windows (Faz 2):**
  - Virtual Machine Platform özelliği açılır, `fvmd` servisi kurulur (tek UAC onayı).
  - Binary'ler Authenticode ile imzalanır. Bunun bir maliyeti var (sertifika ya da Azure Trusted Signing).
- `fvm doctor`: sanallaştırma, `/dev/kvm`, iç içe sanallaştırma (VDS), servis ve disk alanı kontrolü.

---

## 16. Kod kalitesi kuralları

- **Portlar ve adaptörler:** `fvm-core` domain ve trait'leri tutar; platform kodu adaptör crate'lerinde.
- **İsim tek yerde:** binary adı, ayar dizini, ortam değişkeni öneki (`FVM_`), servis adı ve etiket
  öneki tek bir modülde sabit. İsim değişince tek yer değişir.
- **Hata yönetimi:** kütüphanelerde `thiserror`, CLI kenarında `miette`; kütüphanede `unwrap` yok.
- **Durum makinesi:** VM durumları tek yerde, geçişler tipli.
- **Tek sözleşme:** API değişikliği `proto/` üzerinden; `buf breaking` ile CI'da denetlenir.
- **Atomik durum yazımı:** geçici dosyaya yazıp rename.
- **ADR:** mimari kararlar `docs/adr/` altında kısa kayıtlar.
- **CI:** fmt, clippy (`-D warnings`), nextest, cargo-deny, KVM'li runner'da e2e, açılış süresi ölçümü.
  Conventional Commits.

---

## 17. Web sitesi

**Kararlar:** sadece İngilizce. iii.rocks'un görsel dili, kendi kimliğimizle. Alan adı yokken yerelde
geliştirilir; yayın sonra.

### Görsel dil (iii.rocks / Ivy incelemesinden)

- **Renk:**
  - Tam siyah zemin (`#000`) ve kırık beyaz (`#f4f4f4`).
  - Aynı beyazın saydam kademeleri: %60 gövde, %36 soluk, %12 çizgi.
  - Tek renk, vurgu rengi yok.
- **Tipografi:**
  - Dev grotesk başlıklar, iki satır, sıkı satır aralığı.
  - Küçük, büyük harfli, harf aralıklı mono etiketler (`OPEN SOURCE · LINUX`).
  - Kendi kimliğimiz için farklı bir OFL lisanslı grotesk + mono çifti seçilecek (tasarım aşamasında 2-3 deneme).
- **Doku:**
  - Karakterlerle çizilmiş ASCII logo.
  - Girişte canvas ile hareketli ASCII alanı.
  - "Yakında" alanlarında ince çapraz çizgiler.
- **Yerleşim:**
  - Sabit üst menü, kaydırınca aktif bölüm vurgulanır.
  - İki sütunlu bölümler: solda dev başlık, sağda gri metin ve etkileşimli bileşen.
- **Hareket:**
  - Yumuşak `cubic-bezier(0.22, 1, 0.36, 1)` geçişler.
  - `prefers-reduced-motion` desteği.
- **Bizim farkımız:** gri metinler WCAG AA kontrastını geçecek (iii.rocks'taki %36 soluk metin büyük ihtimalle geçmiyor).

### Sayfa akışı (ana sayfa)

1. **Giriş:**
   - Hareketli ASCII alanı ve iki satırlık başlık (ör. "Run anything. / Trust nothing.").
   - Kurulum komutu kutusu, kopyala butonuyla (Linux; Windows "soon").
2. **See it run:** gerçek terminal kayıtları, video değil asciinema benzeri oynatma. Sekmeler:
   - 01 Untrusted binary
   - 02 Pentest lab
   - 03 Persistent box
   - 04 Agent
3. **Isolation first:**
   - `nat` / `none` / `open` / `bridge` sekmeleri.
   - VM → host → LAN → internet rota çizimi.
   - Mono istatistikler: misafir neye erişebilir.
4. **Watch what it touched:** `fvm diff` ve pcap örneği.
5. **Images:** imaj tablosu (ad · mono referans · boyut · açılış süresi).
6. **Built for agents:** `SKILL.md`, solunda çizgi olan mono blokta.
7. **No account. No telemetry. No cloud.:** üstü çizili liste.
8. **Open source / footer.**

### Teknoloji

- Astro (statik) ve özel bileşenler; ASCII alanı küçük, bağımsız bir canvas betiği.
- Dokümantasyon: Starlight, sitenin temasına uyarlanmış.
- CLI referansı `clap` tanımlarından otomatik üretilir.
- Pagefind ile arama.
- Hedef: Lighthouse 100, sıfır gereksiz JS, erişilebilirlik AA.
- Barındırma: alan adı kararıyla birlikte (Cloudflare Pages ücretsiz).

---

## 18. Repolar ve dizin yapısı

| Depo (MeFax, private) | İçerik |
|---|---|
| `fvm` | Ana Rust workspace |
| `fvm-images` | Çekirdek config'i + resmi imaj tarifleri + yayın CI'ı |
| `fvm-web` | Web sitesi, dokümantasyon, kurulum betikleri |

Üç depo yerelde yan yana klonlanır: `fvm`, `fvm-images`, `fvm-web`.

```
fvm/
├─ Cargo.toml                 # workspace, ortak lint ve sürümler
├─ proto/                     # fvmd API + agent API
├─ crates/
│  ├─ fvm-cli/                # `fvm` binary
│  ├─ fvm-daemon/             # `fvmd`
│  ├─ fvm-core/               # domain, durum makinesi, trait'ler, isim sabitleri
│  ├─ fvm-proto/              # üretilmiş kod
│  ├─ fvm-image/              # OCI, depo, erofs, imza
│  ├─ fvm-net/                # pasta, gvproxy, politika, pcap
│  ├─ fvm-driver-chv/         # Linux: Cloud Hypervisor
│  ├─ fvm-driver-hcs/         # Windows: HCS (Faz 2)
│  ├─ fvm-transport/          # vsock / hvsock / unix / named pipe
│  ├─ fvm-term/               # ham mod, resize, akış
│  └─ fvm-agent/              # misafir init + agent
├─ xtask/                     # initramfs, e2e, yardımcı işler
├─ tests/e2e/
├─ skills/fvm/SKILL.md
└─ docs/adr/
```

---

## 19. Yol haritası

### Faz 0: Doğrulama (Linux)
- [x] Cloud Hypervisor + hazır çekirdek + minimal agent (PID 1) ile boot
- [x] vsock üzerinden gRPC `Hello` + `Exec` (PTY'li), gerçek çıkış kodu
- [x] PTY testi: htop, vim, renkler, yeniden boyutlandırma (otomatik testle; insanlı Windows Terminal denemesi kaldı)
- [x] Açılış süresi ölçümü (ilk `exec` dahil): tam `fvm run -- true` medyan 135 ms
- [x] snapshot/restore süresi: `copyonwrite` geri yükleme 34-44 ms, root'suz (ADR 0004)
- [x] Root'suz ağ: passt vhost-user; `nat`/`open`/`none`, port yönlendirme, pcap (ADR 0003). LAN filtresi: seccomp ile (ADR 0008)
- [x] Çıktı: ADR 0001 (mimari) + ADR 0002 (Faz 0 sonuçları); karar: devam

### Faz 1: Linux MVP
- [x] `run / shell / exec / cp / ls / stop / start / rm`, geçici ve kalıcı VM (ADR 0005)
- [ ] Resmi imajlar (Ubuntu, Debian, Fedora, Arch, Alpine), OCI'dan çekme, imza doğrulama. Çekme bitti; Ubuntu 24.04/26.04, Debian 13, Fedora 45, Arch, Alpine ve Kali Docker Hub'dan açılıyor (ajan hazır 109-126 ms). Kütüphane: `fvm images --library`, kısa adlar `kali` ve `arch`. Kalan: imza doğrulama; Docker Hub resmi imajları cosign ile imzalı değil, bu yüzden önce güven kaynağı kararı gerekiyor (şimdilik katmanlar özetlerine göre doğrulanıyor)
- [x] `nat`, `none`, `open` ağ, port yönlendirme, VM içinde VPN: tun ve WireGuard misafirde doğrulandı; `nat` LAN filtresi ADR 0008
- [x] `fvm diff` (ucuz, odak özelliği)
- [x] `fvmd`, `fvm setup`, `fvm doctor` (daemon ihtiyaç anında başlıyor; systemd kullanıcı birimi yok)
- [x] `--json` her yerde, harici komut eklentileri (`fvm-NAME`), `skills/fvm/SKILL.md`
- [x] Kendi çekirdek derlememiz (`fvm-images`, 6.18.66). fvm-images sürümleri private olduğu için `fvm setup` henüz Cloud Hypervisor'ın çekirdeğini indiriyor
- [x] Tam sistem modu (§7.4): `--systemd` ya da imajdaki `fvm.init=systemd` etiketi ajandan sonra PID 1'i systemd'ye devreder; `ubuntu-server` imajı (fvm-images, ghcr.io/mefax/ubuntu-server) SSH, sudo ve araçlarla VDS gibi açılır
- [x] İç içe sanallaştırma: `--nested` (ve `fvm set --nested on|off`) misafire VT-x/AMD-V ve `/dev/kvm` verir; Linux'ta Cloud Hypervisor `nested=on`, Windows'ta HCS `ExposeVirtualizationExtensions`. fvm çekirdeği 6.18.68'den itibaren KVM ve binder içerir ve Linux host'larda da varsayılan çekirdektir

### Faz 2: Windows + pentest
- [x] HCS sürücüsü (ADR 0009, 0011), `fvmd` Windows servisi, gvproxy over hvsock. Kalan: imzalı binary
- [x] `bridge` ağ modu (Linux): `sudo fvm net bridge BR` kullanıcıya kalıcı TAP aygıtları açar, VM'ler bunları root'suz alır; adres ağın DHCP'sinden (ajanda küçük bir DHCP istemcisi)
- [x] snapshot / restore / fork (kimlik hijyeniyle), `fvm net capture`

### Faz 3: Hız ve konfor
- [x] Şablondan anında açılış (Linux, ADR 0004): ilk soğuk açılışta arka planda bellek şablonu, sonraki VM'ler copy-on-write geri yüklemeyle 36-49 ms. Windows'ta henüz yok (Hyper-V kayıtlı durumu yükseltilmiş broker gerektirir)
- [x] Paylaşılan klasörler, `--ttl`, `--idle-stop`, `--restart`
- [x] `fvm events`, kancalar, `fvm ssh-config`, `fvm attach`

### Faz 4: Ekosistem
- [x] `fvm build`, `fvm push`, `docker://` dönüşümü, topluluk kaynakları (`fvm source`), `fvm search`. `fvm build` BuildKit yerine Dockerfile'ın tek aşamalı alt kümesini ajan üzerinden çalıştırır
- [x] `fvm plugin install`, Python / TypeScript SDK (`sdk/`)
- [ ] Web sitesi yayında, imaj kataloğu

### Faz 5: İleri
- [ ] Alan adı bazlı çıkış politikası, sırların proxy'de değiştirilmesi
- [ ] arm64 host, QEMU yedek sürücü, macOS
- [ ] Uzak fvmd (VDS'deki fvmd'yi laptoptan yönetmek)
- [ ] (Belki) VM içinde GUI

Web sitesi işi Faz 1'le paralel yürüyebilir (tasarım ve giriş sayfası); dokümantasyon CLI oturdukça dolar.

---

## 20. Riskler ve açık sorular

1. **Geliştirme ortamı:** Faz 0 KVM'li Linux ister. Seçenekler:
   - Omarchy (dual-boot).
   - Bu Windows makinesinde WSL2 içinde iç içe KVM. CPU sanallaştırma bayrakları WSL VM'ine geçiyor,
     ama mevcut `docker-desktop` dağıtımında `/dev/kvm` yok; normal bir dağıtım kurup denemek gerek.
2. **Rakip hızı:** smolvm ve microsandbox çok hızlı ilerliyor. Odağımızı (pentest + analiz + tam VM) korumalıyız.
3. **Cloud Hypervisor + pasta:** belgelenmiş vhost-user desteği bulunamadı. Yedek yol: kullanıcı ad
   alanı (user namespace) içinde TAP + pasta. Bu yol root gerektirmez.
4. **İsim:** `fvm` Flutter'ın aracıyla çakışıyor; isim tek yerde tutulduğu için değişim ucuz.
5. **VDS üzerinde fvm:** sağlayıcı iç içe sanallaştırmayı açmamışsa çalışmaz; `fvm doctor` söyler.
6. **Windows e2e CI:** GitHub Windows runner'larında iç içe sanallaştırma büyük ihtimalle yok; self-hosted runner gerekebilir.

## 21. Kaynaklar

- smolvm: https://github.com/smol-machines/smolvm
- microsandbox: https://github.com/superradcompany/microsandbox
- Multipass 1.17 (HCS): https://canonical.com/multipass/docs/latest/reference/release-notes/1.17.0/
- Lima v2.3: https://www.cncf.io/blog/2026/11/08/lima-v2-3-native-on-windows-vmnet-on-linux-and-menu-tui/
- Docker Sandboxes mimarisi: https://www.docker.com/blog/why-microvms-the-architecture-behind-docker-sandboxes/
- tuananh/fastvm: https://github.com/tuananh/fastvm
- NanaBox: https://github.com/M2Team/NanaBox
- HCS API: https://learn.microsoft.com/en-us/virtualization/api/hcs/overview
- passt ile root'suz VM ağı: https://developers.redhat.com/articles/2025/07/29/enable-rootless-vms-user-mode-networking-using-passt
