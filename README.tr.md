<div align="center">

# Tickforge

**Limit ve piyasa emirlerini tek çekirdekte fiyat-zaman önceliğiyle eşleştiren, işlemleri ve derinliği canlı bir web terminaline akıtan ve dürüst gecikme ölçümleri yayımlayan, deterministik bir Rust eşleştirme motoru.**

[English](README.md) | Türkçe

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Süpürme anında Tickforge web terminali: manşet, son fiyat, derinlik grafiği, emir defteri, gecikme paneli ve işlem şeridi" width="900">

</div>

> **Durum.** P0-P5 aşamaları tamamlandı: temel ve optimize edilmiş defterli motor, deterministik tekrar oynatmalı iş parçacıklı çalışma zamanı, sıra numaralı piyasa verisi akışına sahip ağ geçidi, botlar, Engine sayfasıyla birlikte web terminali ve bir gözlemlenebilirlik profili. İsteğe bağlı modüller M6 (özellik testleri), M3 (kendi kendine işlem engelleme ve risk), M1 (günlük ve anlık görüntüler) ve M4 (gecikme laboratuvarı) da tamamlandı; bkz. [Modüller](#modüller). Ardından deponun tamamı incelendi ve bulguları düzeltildi. Ayrıntılar için [Proje durumu](#proje-durumu).

**Göz atmaya değer:**

- **Sıfır ayırmalı, temel sürüme karşı fuzz edilen yoğun emir defteri.** Optimize defter tick indeksli bir seviye dizisi, bir doluluk bit haritası ve her seviye için gömülü listeli bir emir slab'i tutar; sayan bir ayırıcı, ısınmadan sonraki 400 bin komutta 0 ayırma gösterir (`BTreeMap` temel sürüm yaklaşık 42 bin yapar). Bir diferansiyel test, aynı 1M komutluk tohumlu akışı iki defterden ve dar bir 64 tick'lik pencereden geçirip her olayı karşılaştırır ([ADR 0003](docs/adr/0003-optimised-book.md)).
- **Deterministik tekrar oynatma.** Motor tek iş parçacıklıdır ve async kod içermez. Kaydedilmiş 1.000.000 komutluk bir akış, iki defterde de, halka tamponlarıyla ya da onlarsız, aynı çıktı özetini verir: `0x9b98f41b573bc4c5`.
- **Miri ile denetlenen kendi SPSC halkası.** Ağ geçidi ve motor yalnızca önceden ayrılmış, önbellek dolgulu, Release/Acquire sıralamalı tek üretici/tek tüketici halkalarıyla konuşur; CI, halkanın testlerini katı provenance ile miri altında çalıştırır ([ADR 0002](docs/adr/0002-spsc-ring-buffer.md)).
- **Kendi testlerinde saldırıya uğrayan bir ağ geçidi.** Sel saldırıları, bozuk ve aşırı büyük girdiler ve oturumlar arası kurcalama saldırı testleriyle kapsanır: hız sınırları, boyut sınırları, bağlantı ve abonelik tavanları, sahiplik denetimi, bağlantı kopunca iptal ve `overloaded` reddi olarak geri basınç ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **60 fps Canvas terminali.** Derinlik grafiği ve merdiven, birleştirilmiş bir akıştan (her seviyenin son derinliği 50 ms'de bir) her animasyon karesinde Canvas'a çizilir ve bir tarayıcı testi piyasa hareket ederken kare hızını denetler; her mesaj bir sıra numarası taşır, böylece istemci boşlukları fark edip anlık görüntüden yeniden eşitlenir.
- **Dürüst gecikme ölçümleri.** p50, p99, p99.9 ve en yüksek değerli HDR histogramları, eşgüdümlü atlamayı (coordinated omission) sayan açık döngülü bir yük testi ve paylaşımlı bir makinede kuyruğun nereden geldiğini anlatan yazılı bir inceleme ([docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency)).
- **Tam sayılarla fiyat-zaman önceliği.** Her fiyat seviyesinde katı FIFO, miktarı artıran bir değişiklik kuyruktaki yerini kaybeder; fiyat ve miktarlar tam sayı tick ve lot değerleridir, asla kayan nokta değildir.

## Demo

<img src="docs/images/terminal.png" alt="Demo botları çalışırken sakin bir piyasada Tickforge web terminali: manşet, son fiyat, derinlik grafiği, emir merdiveni, verim ve gecikme panelleri ve işlem şeridi" width="900">

Demo botları çalışırken sakin bir piyasada terminal: piyasa yapıcılar hareket eden bir adil değerin çevresinde fiyat verir, alıcılar onlara karşı işlem yapar; derinlik grafiği, merdiven, işlem şeridi, saniyedeki emir sayacı ve gecikme paneli canlı güncellenir. En üstteki görüntü aynı ekranın bir balina süpürmesi anıdır: büyük bir piyasa emri, yapıcılar yeniden fiyat verene kadar birkaç seviyeyi temizler. Kendiniz başlatmak için [Hızlı başlangıç](#hızlı-başlangıç) bölümündeki komutları kullanın.

## Özellikler

- **Tek sembollü emir defteri.** FIFO kuyruklu fiyat seviyeleri ve emir kimliğiyle O(1) iptal; `BTreeMap` temel sürüm ve yoğun tick dizili defter aynı `Book` trait'i arkasında çalışır, varsayılan yoğun defterdir.
- **Emir türleri.** Limit, piyasa, iptal ve iptal-değiştir (amend).
- **Değişmez denetleyicisi.** Debug derlemelerinde her olaydan sonra: en iyi alış en iyi satıştan düşüktür ve seviye toplamları emirlerin toplamına eşittir.
- **Halka tamponlu motor iş parçacığı.** Bir sıralayıcı her komuta motor sıra numarasını verir; bir test kaydedilmiş bir akışı sabitlenmiş bir çıktı özetine kadar tekrar oynatır.
- **Ağ geçidi.** WebSocket (`/ws` üzerinde JSON, `/ws/bin` üzerinde postcard ikili kodlama) ve REST emir girişi, her emrin sahibine işlem raporları, sıra numaralı, boşluk kurtarmalı ve abonelik başına birleştirmeli anlık görüntü ve delta akışı ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **Oturumlar ve hesaplar.** Bearer token'lı REST oturumları, bağlantı kopunca iptal ve risk limitleri, pozisyonlar ve kendi kendine işlem engelleme için birden çok oturumun paylaşabildiği adlandırılmış hesaplar ([Accounts](docs/PROTOCOL.md#accounts)).
- **Botlar.** Rastgele yürüyüş şeklindeki adil değer çevresinde fiyat veren ve envantere göre kayan piyasa yapıcılar, Poisson alıcılar ve defteri ara sıra süpüren bir "balina".
- **Web terminali.** Derinlik grafiği, emir merdiveni, işlem şeridi, verim sayacı, gecikme paneli ve kendi emirlerim paneli; ayrıca emir yolunu, kıyaslama sonuçlarını ve determinizm kanıtını gösteren bir Engine sayfası ve bir gecikme laboratuvarı sayfası.
- **Kıyaslamalar.** Defter için criterion kıyaslamaları ve iş parçacıklı çalışma zamanından kapalı ve açık döngüyle geçen bir yük aracı ([Kıyaslamalar](#kıyaslamalar)).
- **Gözlemlenebilirlik.** Ağ geçidinden Prometheus, Tempo ve hazır kurulu bir Grafana panosuna OpenTelemetry metrikleri ve izleri; trace kimliğini taşıyan JSON günlükleri ([Gözlemlenebilirlik](#gözlemlenebilirlik)).

İsteğe bağlı modüller (özellik testleri, kendi kendine işlem engelleme ve işlem öncesi risk, günlük ve anlık görüntüler, gecikme laboratuvarı) [Modüller](#modüller) bölümünde anlatılır.

Hedef dışı olanlar: bir motorda birden fazla sembol, gerçek borsalara bağlantı ya da gerçek para, kayan noktalı fiyat veya miktar.

## Mimari

```mermaid
flowchart LR
  subgraph Clients
    WEB["Web terminal<br/>Next.js + Canvas"]
    BOTS["Bots<br/>market makers, takers"]
  end
  subgraph Gateway["Gateway (Axum, tokio)"]
    WSIN["WS / REST order entry<br/>validation, rate limit"]
    MD["Market-data publisher<br/>WS fan-out, conflation"]
  end
  subgraph Core["Engine thread"]
    RBIN[["Inbound ring buffer<br/>SPSC, pre-allocated"]]
    SEQ["Sequencer<br/>assigns seq no."]
    ME["Matching engine<br/>price-time priority"]
    RBOUT[["Outbound ring buffer"]]
  end
  JRN[("Journal (M1)<br/>append-only file")]
  OTEL["OTel → Prometheus / Grafana"]

  WEB -- orders --> WSIN
  BOTS -- orders --> WSIN
  WSIN --> RBIN --> SEQ --> ME --> RBOUT --> MD
  MD -- "trades, L2 deltas" --> WEB
  MD -- fills --> BOTS
  SEQ -. "M1" .-> JRN
  Gateway -.-> OTEL
```

Emirler ağ geçidinden girer, gelen halka tamponu üzerinden motor iş parçacığına geçer, sıralanır ve eşleştirilir, ardından giden halka tamponu üzerinden piyasa verisi yayımcısına çıkar. Tam kritik yol sıra diyagramı, bileşenler ve mesaj listesi [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) dosyasındadır.

## Ekran görüntüleri

Terminal, Engine ve gecikme laboratuvarı görüntüleri, çalışan yığından headless Chromium ile [`web/e2e/screens.spec.ts`](web/e2e/screens.spec.ts) tarafından alınır; bu test yalnızca `SCREENSHOTS=1` ile çalışır, böylece CI görüntüleri hiçbir zaman yeniden yazmaz. Grafana görüntüsü `observability` profilinin panosunu gösterir.

### Süpürme anında terminal

Bir balinanın piyasa emri birkaç satış seviyesini az önce temizledi: manşet süpürmeyi bildirir, derinlik grafiği ve merdiven incelen tarafı gösterir, işlem şeridi de oluşan işlemleri listeler.

![Süpürme anında terminal](docs/images/terminal-sweep.png)

### Sakin piyasada terminal

Aynı sayfa iki süpürme arasında: yapıcılar iki tarafa da fiyat verir, işlem şeridi alıcıların işlemleriyle dolar.

![Sakin piyasada terminal](docs/images/terminal.png)

### Engine sayfası

`/engine` sayfası: ağ geçidinden piyasa verisine emir yolu, temel ve yoğun defterin kıyaslama sonuçları, determinizm kanıtı ve rakamların ölçüldüğü makine.

![Engine sayfası: emir yolu, kıyaslama sonuçları, determinizm kanıtı ve makine özellikleri](docs/images/engine.png)

### Gecikme laboratuvarı

`/latency` sayfası: canlı hizmet süresi histogramı ve yüzdelik merdiveni, saniyelik yüzdelikler, halka doluluğu, kaydedilmiş önce/sonra ve eşgüdümlü atlama karşılaştırmaları, her sürüm için CPU alev grafikleri.

![Gecikme laboratuvarı sayfası: yüzdelik merdivenli canlı gecikme histogramı, zaman içinde gecikme, halka doluluğu, önce/sonra karşılaştırmaları ve iki defterin alev grafikleri](docs/images/latency.png)

### Grafana panosu

Gözlemlenebilirlik profilinin hazır kurulu panosu: saniyedeki emir, aşamalara göre eşleştirme gecikmesi yüzdelikleri, halka doluluğu ve defter derinliği.

![Grafana panosu: saniyedeki emir, aşamalara göre eşleştirme gecikmesi yüzdelikleri, halka doluluğu ve defter derinliği](docs/images/grafana.png)

## Modüller

Çekirdek motorun üzerine kurulan isteğe bağlı modüller. Her birinin kendi karar kaydı ya da doküman bölümü vardır.

### Özellik testleri (M6)

Eşleştirme kuralları [Matching rules](docs/PROTOCOL.md#matching-rules) bölümünde yazılıdır ve bu bölümden bilerek basit tutulmuş bir referans motor yazılmıştır (tek düz bir `Vec`, doğrusal taramalar). Özellik testleri, ortak bir üreticiden gelen rastgele akışları (isteğe bağlı önceden doldurulmuş bir defter, hareket eden bir orta fiyat çevresinde kümelenen fiyatlar, sınır fiyat ve miktarlar, yinelenen ve bilinmeyen kimlikler, arkasında başka emirler bekleyen emirlerin değiştirilmesi, defterden büyük piyasa emirleri, iptal fırtınaları) referans motordan, temel defterden, yoğun defterden ve 64 tick'lik bir yoğun defterden geçirir; aynı olayları ve durumu, değişmezleri, miktarın korunmasını ve deltalardan yeniden kurulan bir L2 defterini şart koşar. Başarısızlıklar birkaç adıma küçültülür; yoğun deftere bilerek sokulan hataların her biri yakalanır.

Deneyin: `cargo test -p engine --release --test property` (release'te 2048, debug'da 256 durum; `PROPTEST_CASES` ile ölçeklenir).

### Kendi kendine işlem engelleme ve işlem öncesi risk (M3)

Kendi kendine işlem engelleme (STP) motorda, iki defterin eşleştirme döngüsünün içinde yaşar ve gelen her emir için seçilir: `none`, `cancel_newest`, `cancel_oldest` ya da `cancel_both`; aynı hesabın bütün emirleri arasında uygulanır. Kaldırdığı bir emir `self_trade` nedenli sıradan bir `cancelled` raporu alır ve sabitlenmiş determinizm özeti değişmez ([ADR 0004](docs/adr/0004-self-trade-prevention.md)). Ağ geçidinde her yeni emir ve değişiklik, motora ulaşmadan önce hesap başına işlem öncesi risk denetimlerinden geçer: emir büyüklüğü, nominal tutar, bir fiyat bandı ve pozisyonu artı onu büyütecek taraftaki tüm açık miktarı kapsayan bir pozisyon limiti. Denetimler, komutların sıralandığı tek nokta olan köprü iş parçacığında çalışır; böylece arada başka bir emir aynı payı kullanamaz ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).

Deneyin: `cargo test -p engine --test self_trade` her modun olay sırasını sabitler, `cargo test -p gateway --test risk --test attack_risk` risk denetimlerini kapsar.

### Günlük ve anlık görüntüler (M1)

Motorun çıktısı değil girdisi günlüğe yazılır ve tüm G/Ç motor iş parçacığının dışında kalır: bir tap her komutu bir SPSC halkası üzerinden yazıcı iş parçacığına iter; yazıcı sağlama toplamlı kayıtlar ekler, en fazla 5 ms'de bir fsync yapar ve komutları kendi gölge defterine uygulayıp her 250.000 komutta bir anlık görüntüsünü alır. Kurtarma en yeni geçerli anlık görüntüyü yükler ve gerisini tekrar oynatır; yarım kalmış son kayıt kesilir, başka her hasar bir hatadır. Ağ geçidi hizmet vermeden önce kurtarır, kurtarılan bekleyen emirleri iptal eder (oturumlar kalıcı değildir) ve motor sıra numaralarıyla emir kimliklerini sürdürür; emir kimlikleri yeniden başlatmalar arasında asla yeniden kullanılmaz ([ADR 0005](docs/adr/0005-input-journal-and-snapshots.md), [Restart with a journal](docs/PROTOCOL.md#restart-with-a-journal)).

Deneyin, demo yığını çalışırken (`--profile demo`): `bash scripts/journal-crash.sh` ağ geçidi container'ını `SIGKILL` ile öldürür, yeniden başlatır ve en azından günlüğün yazdığı her şeyi kurtardığını denetler. CI aynı betiği çalıştırır.

### Gecikme laboratuvarı (M4)

Ağ geçidi `GET /latency` sunar: pencere ve kümülatif HDR histogramları, p50'den en yüksek değere bir merdiven, 120 saniyelik saniyelik yüzdelikler ve gelen ve giden halkaların doluluğu. Web `/latency` sayfası bunu saniyede bir sorgular; kaydedilmiş yük aracı karşılaştırmalarını (temel ve yoğun defter, kapalı ve açık döngü) ve her sürüm için iki defterin CPU alev grafiklerini ekler.

Deneyin: yığını demo profiliyle başlatın ve http://localhost:3000/latency adresini açın. `bash scripts/flamegraph.sh` yeni alev grafiklerini bir Linux container'ında kaydeder ve `web/public/flamegraphs/<version>/` altına yazar.

![Gecikme laboratuvarı sayfası: yüzdelik merdivenli canlı gecikme histogramı, zaman içinde gecikme, halka doluluğu, önce/sonra karşılaştırmaları ve iki defterin alev grafikleri](docs/images/latency.png)

Uç nokta ve alanları: [`GET /latency`](docs/PROTOCOL.md#get-latency).

## Teknoloji yığını

| Bileşen | Yol | Yığın |
|---|---|---|
| engine | [`crates/engine`](crates/engine) | Rust, async yok, ısınmadan sonra sıcak yolda ayırma yok; varsayılan olarak yoğun tick dizili defter, karşılaştırma için `BTreeMap` temel sürüm; günlük ve anlık görüntüler; criterion kıyaslamaları, proptest |
| ring | [`crates/ring`](crates/ring) | SPSC halka tamponu, ikinin kuvveti kapasite, önbellek dolgulu baş ve kuyruk |
| gateway | [`crates/gateway`](crates/gateway) | Axum 0.8 ve tokio, WebSocket ve REST; arayüz için JSON, botlar için postcard ikili kodlama; HDR histogramları; OpenTelemetry OTLP dışa aktarımı |
| bots | [`crates/bots`](crates/bots) | tokio-tungstenite üzerinde piyasa yapıcı, alıcı ve balina botları |
| web | [`web`](web) | Next.js 16, React 19, TypeScript; derinlik grafiği ve merdiven için Canvas, gecikme grafikleri için SVG; Vitest, Playwright, ESLint |
| deploy | [`deploy`](deploy) | Docker Compose; `observability` profilinde OpenTelemetry Collector, Prometheus, Tempo ve Grafana |
| derleme ve CI | [`Cargo.toml`](Cargo.toml), [`rust-toolchain.toml`](rust-toolchain.toml), [`.github/workflows`](.github/workflows) | Cargo çalışma alanı, pnpm, GitHub Actions |

## Hızlı başlangıç

**Gereksinimler:** Docker ve Docker Compose. Container dışında çalışmak için: [`rust-toolchain.toml`](rust-toolchain.toml) dosyasında sabitlenen Rust araç zinciri (1.99.1, rustup otomatik seçer) ve terminal için Node.js 22 (CI'ın kullandığı sürüm) ile pnpm 12.8.1 ([`web/package.json`](web/package.json) içindeki `packageManager`).

Ağ geçidi ve web terminali tek komutla başlar:

```sh
docker compose -f deploy/docker-compose.yml up --build
```

Piyasa yapıcı, alıcı ve balina botları için `demo` profilini; OpenTelemetry Collector, Prometheus, Tempo ve hazır kurulu bir Grafana panosu için `observability` profilini ekleyin:

```sh
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up --build
```

| Servis | Port | Profil | Değiştirme |
|---|---|---|---|
| Gateway (REST, `/ws`, `/ws/bin`) | 8080 | varsayılan | `TICKFORGE_GATEWAY_PORT` |
| Web terminali (`/`, `/engine`, `/latency`) | 3000 | varsayılan | `TICKFORGE_WEB_PORT` |
| Grafana (anonim izleyici, "Tickforge gateway" panosu) | 3001 | observability | `TICKFORGE_GRAFANA_PORT` |
| Prometheus | 9090 | observability | `TICKFORGE_PROMETHEUS_PORT` |
| OTLP/HTTP (collector) | 4318 | observability | `TICKFORGE_OTLP_PORT` |

Portlar `127.0.0.1` üzerinde yayımlanır; `TICKFORGE_PUBLISH_IP` onları dışarı açar, ancak kimlik doğrulaması olmayan OTLP alıcısı yalnızca `TICKFORGE_OTLP_PUBLISH_IP` ile taşınır. Terminalin tarayıcı WebSocket bağlantıları `TICKFORGE_GATEWAY_PORT` değerini izler. Botların yayımlanan portu yoktur. `scripts/smoke.sh` çalışan bir yığını denetler (ağ geçidi ve web sağlık uç noktaları, terminalin ana sayfası).

Yerel ağdan erişim için `TICKFORGE_PUBLISH_IP=0.0.0.0` ayarlayın. Yerel ağ adı kullanıyorsanız terminalin tam Origin değerini açıkça belirtin, örneğin `TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000`. `TICKFORGE_PUBLIC_WS` boşsa terminal, sayfayı sunan makinenin 8080 portuna bağlanır. WebSocket bağlantılarında `Host` ile eşleşen, geri döngü dışındaki IP adreslerine otomatik olarak izin verilir. Bkz. [Browser origins](docs/PROTOCOL.md#browser-origins).

Bütün uç noktalar ve mesajlar [docs/PROTOCOL.md](docs/PROTOCOL.md) dosyasında listelenir.

## Gözlemlenebilirlik

`observability` compose profili bir OpenTelemetry Collector, Prometheus, Tempo ve hazır kurulu panolu Grafana ekler:

```sh
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up -d --wait
```

Grafana http://localhost:3001 adresinde (anonim izleyici, ana pano "Tickforge gateway"), Prometheus http://localhost:9090 adresindedir; ikisi de `127.0.0.1`'e bağlıdır. Ağ geçidi OTLP ile collector'a aktarır, collector da Prometheus ve Tempo'ya dağıtır. Profil olmadan ya da `OTEL_EXPORTER_OTLP_ENDPOINT` boşken dışa aktarım kapalıdır; dışa aktarıcılar sınırlı kuyruklarla kendi iş parçacıklarında çalışır, böylece emir yolundaki hiçbir şey telemetriyi beklemez.

- **Metrikler.** Türüne göre motora verilen emirler (`tickforge_orders_total`), toplam ve aşamaya göre (inbox, bridge, engine) eşleştirme gecikmesi, taraf başına defter seviyeleri ve miktarı, halka doluluğu ve kapasitesi, açık bağlantılar, piyasa verisi aboneleri, nedene göre retler ve her iş parçacığı grubunun CPU beklediği süre.
- **İzler.** Ağ geçidinin kabulünden motorun yanıtına kadar her emir komutu için bir `order` span'i, ayrıca `http_request` ve `ws_session` span'leri; varsayılan olarak kök izlerin %1'i tutulur (`TICKFORGE_TRACE_RATIO`). Grafana'da Explore altında, Tempo veri kaynağıyla aranır.
- **Günlükler.** stdout'a JSON satırları; örneklenmiş bir iz içinde yazılan satır onun `trace_id` değerini taşır. Ağ geçidi her 10 saniyede bir, aşama başına yüzdelikler ve köprü iş parçacığı için bir takılma dedektörü içeren bir gecikme penceresi satırı yazar.

<img src="docs/images/grafana.png" alt="Grafana panosu: saniyedeki emir, aşamalara göre eşleştirme gecikmesi yüzdelikleri, halka doluluğu ve defter derinliği" width="900">

Bütün metrikler, iz düzeni, ayarlar ve kuyruk gecikmesi bulguları [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) dosyasındadır.

## Kıyaslamalar

İki defter aynı `Book` trait'i arkasında çalışır: P1'deki `BTreeMap` **temel** (baseline) defter ve P5'teki **yoğun** (dense) tick dizili defter ([ADR 0003](docs/adr/0003-optimised-book.md)). Yük aracı, 100.000 ısınma komutundan sonra tohumlu tekrar akışından 1.000.000 komutu (limit, piyasa, iptal, değiştirme, ret) iş parçacıklı çalışma zamanından geçirir: üretici iş parçacığı, gelen SPSC halkası, motor iş parçacığı, giden SPSC halkası, okuyucu iş parçacığı; iş parçacıkları çekirdeğe sabitlenmemiştir. Gecikme komut başınadır; gönderim anından o komutun ilk olayının geri okunmasına kadar, mikrosaniye cinsinden, bir HDR histogramından alınır. Her satır 3 çalıştırmanın medyanıdır.

| Defter | Mod | Motor boştayken | Emir/sn | p50 (µs) | p99 (µs) | p99.9 (µs) | En yüksek (µs) |
|---|---|---|---|---|---|---|---|
| baseline | kapalı döngü (1.024 uçuşta) | busy-spin | 14,62M | 68,22 | 107,33 | 147,20 | 166,01 |
| dense | kapalı döngü (1.024 uçuşta) | busy-spin | **19,51M** | 0,60 | 57,92 | 552,96 | 710,65 |
| baseline | açık döngü, 1,0M/sn | 1.024 yoklama döner, sonra park eder | 1,00M | 0,70 | 687,62 | 3.276,80 | 4.194,30 |
| dense | açık döngü, 1,0M/sn | 1.024 yoklama döner, sonra park eder | 1,00M | 0,60 | 813,05 | 2.996,22 | 3.960,83 |
| baseline | açık döngü, 1,0M/sn | busy-spin | 1,00M | 0,90 | 1.262,59 | 2.904,06 | 3.627,01 |
| dense | açık döngü, 1,0M/sn | busy-spin | 1,00M | 0,60 | 910,85 | 3.186,69 | 3.923,97 |

Kapalı döngü en yüksek verimi ölçer; gecikmesi gerçek gönderim anında damgalandığı için eşgüdümlü atlamadan etkilenir. Açık döngü saniyede 1.000.000'luk sabit bir takvimi izler ve *planlanan* gönderim anından ölçer; böylece herhangi bir duraklamanın arkasındaki kuyruklanma da sayılır. Bu yükte iki defter de yetişir; kuyruğu defter değil, sabitlenmemiş iş parçacıklarıyla meşgul bir masaüstündeki işletim sistemi zamanlaması belirler.

- **Yalnızca defter (criterion, medyan verim):** temel → yoğun; ekleme 12,6M → 34,7M komut/sn (2,8x), iptal 11,9M → 42,2M (3,5x), eşleştirme 17,2M → 20,5M (1,2x), 100 bin tohumlu komutun tekrarı 12,4M → 30,2M (2,4x).
- **Isınmadan sonra sıfır ayırma:** sayan bir global ayırıcı, 100.000 komutluk ısınmadan sonraki 400.000 komutta yoğun defter için 0 ayırma görür; temel sürüm 42.398 ayırma yapar.
- **Determinizm:** `cargo test -p engine --release determinism`, 1.000.000 komutu (18.478.244 günlük baytı, 2.056.225 olay, 377.841 işlem, 512 bekleyen emir, 0 sıra boşluğu) iş parçacıklı çalışma zamanından ve doğrudan, iki defterle ve 64 tick'lik yoğun bir pencereyle tekrar oynatır; beş çalıştırmanın hepsi `0x9b98f41b573bc4c5` özetini verir.

**Makine:** AMD Ryzen 5 7600 (6 çekirdek / 12 iş parçacığı), Windows 11 Pro 10.0.26300, rustc 1.99.1, thin LTO'lu release derleme, 9 Aralık 2026'da ölçüldü.

Bu sayılar boşta, yalıtılmış bir kıyaslama makinesinde değil, başka uygulamaların çalıştığı bir masaüstünde ölçüldü; bu yüzden mutlak değerler gürültülüdür, defterler arasındaki oranlar ise çalıştırmalar boyunca korundu. Yeniden üretmek için:

```sh
bash scripts/loadtest.sh      # load harness, rewrites docs/benchmarks/results.md
cargo bench -p engine         # criterion: add, cancel, match, replay
```

Tam rapor [docs/benchmarks/results.md](docs/benchmarks/results.md) dosyasındadır; aynı rakamlar terminalin Engine sayfasında da yer alır. Demo botları altında ağ geçidinden geçen gecikme ve kuyruğun nereden geldiği [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency) dosyasındadır.

## Testleri çalıştırma

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test -p engine --release --locked determinism   # 1M-command replay, pinned output hash

# The ring under miri (nightly toolchain with the miri component)
MIRIFLAGS=-Zmiri-strict-provenance cargo +nightly miri test -p tickforge-ring --locked -- --skip two_thread_stress

cd web
pnpm install --frozen-lockfile
pnpm lint && pnpm exec tsc --noEmit && pnpm test && pnpm build
pnpm exec playwright install chromium   # once
pnpm e2e                                # browser end-to-end tests against a running stack
```

rustup araç zincirini `rust-toolchain.toml` dosyasından seçer; miri için `miri` bileşenli bir nightly araç zinciri gerekir. Ağ geçidi testleri motoru süreç içinde başlatır, bu yüzden Rust testleri çalışan bir yığın gerektirmez. Uçtan uca testler headless Chromium ile çalışan bir yığına karşı koşar: terminal `WEB_URL` (varsayılan http://localhost:3000), ağ geçidi `GATEWAY_URL` (varsayılan http://localhost:8080) adresindedir; `demo` profiliyle botların hareketini kullanırlar, profil yoksa piyasayı kendileri hareket ettirirler.

## CI

Tek bir iş akışı, `ci`, pull request'lerde ve `main`'e push'larda salt okunur bir token ile çalışır:

- **rust:** `rust-toolchain.toml` dosyasındaki araç zinciri, ardından `cargo fmt`, tüm hedeflerde `-D warnings` ile `cargo clippy`, `cargo test --workspace` ve release'te 1M komutluk determinizm testi.
- **miri:** halkanın testleri nightly üzerinde `-Zmiri-strict-provenance` ile miri altında, iki iş parçacıklı stres testi hariç.
- **web:** pnpm ve Node 22, `pnpm install --frozen-lockfile`, ardından lint, `tsc --noEmit`, birim ve bileşen testleri ve üretim derlemesi.
- **docker:** rust ve web'den sonra `scripts/tests` altındaki betik ve Compose denetimleri; ardından imajlar derlenir, yığın başlatılır ve `scripts/smoke.sh` onu denetler.
- **demo profili:** aynı iş, botları bu yığın üzerinde başlatır.
- **Playwright uçtan uca ve kare zamanlaması:** çalışan yığına karşı headless Chromium: terminalde girilen, değiştirilen ve iptal edilen bir emir, Engine sayfası, gecikme laboratuvarı ve piyasa hareket ederken derinlik grafiği ile merdivenin 60 fps'te yeniden çizilmesi. Bir test başarısız olursa trace'ler yüklenir.
- **Günlükten çökme kurtarma:** `scripts/journal-crash.sh` ağ geçidi container'ını `SIGKILL` ile öldürür ve günlükten kurtardığını denetler.

Bir pull request yalnızca CI yeşilse birleştirilir.

## Güvenlik notları

Tickforge bir demo borsasıdır: kendi makinenizde güvenle çalışır ve ağ geçidi düşmanca istemcilere karşı sertleştirilmiştir, ancak hesaplar self-service'tir ve arkalarında bir kimlik yoktur.

- **Geri döngüye bağlı.** Ağ geçidi programı varsayılan olarak `127.0.0.1`'e bağlanır (`TICKFORGE_BIND`), Compose da her portu `127.0.0.1` üzerinde yayımlar. `TICKFORGE_PUBLISH_IP` onları bilerek dışarı açar; kimlik doğrulaması olmadan yazma kabul eden OTLP alıcısı, `TICKFORGE_OTLP_PUBLISH_IP` taşımadıkça geri döngüde kalır ([Running it](docs/OBSERVABILITY.md#running-it)).
- **Sahiplik denetimleri.** REST oturum token'ları ve hesap anahtarları işletim sisteminin rastgele kaynağından alınan 256 bittir. Bir emir onu veren oturuma aittir: başka bir oturum, var olmayan bir kimlikteki gibi aynı `404 unknown_order` yanıtını alır. Oturumun süresinin dolması, `DELETE /session` ve kapanan bir WebSocket, oturumun canlı emirlerini iptal eder ([Endpoints](docs/PROTOCOL.md#2-endpoints)).
- **Tarayıcı Origin'leri.** Durum değiştiren REST yolları ve WebSocket yükseltmeleri `Origin` değerini bir izin listesine göre denetler; yasak, opak ya da yinelenen bir Origin, herhangi bir hesap ya da oturum ayrılmadan `403` alır ([Browser origins](docs/PROTOCOL.md#browser-origins)).
- **Hız ve boyut sınırları.** Mesajlar ve baytlar için bağlantı başına ve IP başına token kovaları, 4096 baytlık mesaj sınırı ve 16 KiB'lık kesin çerçeve sınırı, bağlantı tavanları (1024 WebSocket, IP başına 64; 4096 TCP bağlantısı, IP başına 128), 5 saniyelik HTTP başlık ve gövde zaman aşımları, piyasa verisi abonelik tavanları, sahip başına 1000 açık emir ve IP başına 128 hesap. İstemci IP'si TCP eşinin adresidir; yönlendirme başlıkları yok sayılır ([Errors and hardening](docs/PROTOCOL.md#6-errors-and-hardening)).
- **Sınırsız kuyruklar yerine geri basınç.** Dolu bir komut kuyruğu emirleri `overloaded` ile reddeder ve motora asla yığmaz; okumayı bırakan bir istemci yazma zaman aşımı içinde kapatılır ve yerlerini boşaltır.
- **İşlem öncesi risk.** Hesap başına emir büyüklüğü, nominal tutar, fiyat bandı ve pozisyon limitleri, emir motora ulaşmadan denetlenir ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).
- **Salt okunur gözlemlenebilirlik.** Grafana anonim kullanıcılara Viewer rolünü verir, giriş formu ve basic auth kapalıdır; Prometheus yaşam döngüsü uç noktaları olmadan çalışır.
- **Container'lar ve sayfalar.** Ağ geçidi, bot ve web imajları root olmayan kullanıcılarla çalışır; web terminali her istekte bir Content-Security-Policy gönderir.

Deponun tamamı doğruluk ve güvenlik açısından incelendi (yerel bir yığına dinamik saldırılar, açık sınıfına göre statik inceleme, her bulgunun bağımsız olarak doğrulanması). İnceleme 6 orta ve 21 düşük önemde sorun buldu, kritik ya da yüksek önemde sorun bulmadı; hepsi PR #11-#19'da regresyon testleriyle düzeltildi. Ağ geçidinin kendi TLS'i yoktur; başka makinelere hizmet vermeden önce önüne TLS sonlandıran bir ters vekil koyun.

## Proje durumu

| Aşama | Kapsam | Durum |
|---|---|---|
| P0 | İskelet: Cargo çalışma alanı, Next.js uygulaması, Compose, CI | Yapıldı |
| P1 | Defter ve eşleştirme (BTreeMap temel sürüm), senaryo testleri, değişmez denetleyicisi | Yapıldı |
| P2 | Motor iş parçacığı, halka tamponları, sıralayıcı, deterministik tekrar | Yapıldı |
| P3 | Ağ geçidi ve piyasa verisi, anlık görüntü ve delta akışı, boşluk kurtarma | Yapıldı |
| P4 | Botlar ve web terminali | Yapıldı |
| P5 | Performans turu (yoğun defter), kıyaslamalar, Engine sayfası, gözlemlenebilirlik profili | Yapıldı |

İsteğe bağlı modüller ([Modüller](#modüller)):

| Modül | Kapsam | Durum |
|---|---|---|
| M6 | Referans motora karşı özellik tabanlı testler | Yapıldı |
| M3 | Kendi kendine işlem engelleme ve işlem öncesi risk ([ADR 0004](docs/adr/0004-self-trade-prevention.md)) | Yapıldı |
| M1 | Olay kaynaklı günlük ve anlık görüntüler ([ADR 0005](docs/adr/0005-input-journal-and-snapshots.md)) | Yapıldı |
| M4 | Gecikme laboratuvarı sayfası | Yapıldı |

Takvime alınmamış diğer fikirler: gelişmiş emir türleri, daha fazla bot stratejisi, geçmiş veri tekrarı ve çoklu sembol parçalama.

Güncel durum [docs/STATUS.md](docs/STATUS.md) dosyasında izlenir.

### Tasarım kararları

Mimari karar kayıtları [docs/adr/](docs/adr/) altında tutulur; şablon [docs/adr/0000-template.md](docs/adr/0000-template.md) dosyasıdır.

- [ADR 0001: Emir defteri veri yapıları](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: Geçit ile motor arasındaki SPSC halka tamponu](docs/adr/0002-spsc-ring-buffer.md)
- [ADR 0003: Optimize edilmiş emir defteri](docs/adr/0003-optimised-book.md)
- [ADR 0004: Eşleştirme motorunda kendi kendine işlem engelleme](docs/adr/0004-self-trade-prevention.md)
- [ADR 0005: Girdi günlüğü ve defter anlık görüntüleri](docs/adr/0005-input-journal-and-snapshots.md)

Planlanan konu: birleştirme.

### Bilinen sınırlamalar

- **Motor başına tek sembol.** Her motor tek sembollü bir defter çalıştırır; çoklu sembol parçalama takvimde yok.
- **Oturumlar yeniden başlatmadan sağ çıkmaz.** Oturumlar, REST token'ları ve hesaplar günlüğe yazılmaz. Yeniden başlatmadan sonra bekleyen emirler iptal edilir, defter boş başlar ve akış sıra numarası yeniden 0'dan başlar ([Restart with a journal](docs/PROTOCOL.md#restart-with-a-journal)).
- **Kalıcılık asenkrondur.** İşlem raporları komut yazılmadan önce gönderilir. Bir süreç çökmesi, yazıcının henüz yazmadığı komutları (genellikle hiçbirini) kaybettirebilir, güç kesintisi ise son birkaç milisaniyeyi de; bu durumda o komutların motor sıra numaraları yeniden verilir. Emir kimlikleri bir süreç çökmesinden sonra asla yeniden kullanılmaz; güç kesintisinden sonra bu en iyi çaba düzeyindedir.
- **Günlüğün uç durumları.** Daha küçük bir halkayla birlikte kaybolan rezervasyon dosyası, aynı anda hasar gören birkaç anlık görüntü, kullanılamayan ara bir anlık görüntü ve kilit dosyası olmadan salt okunur kurtarma tam olarak korunmaz ([ADR 0005, Known limits](docs/adr/0005-input-journal-and-snapshots.md#known-limits)).
- **Self-service hesaplar.** IP başına hesap tavanı risk limitlerinin ne kadar çoğaltılabileceğini sınırlar, ama bir hesabı bir kişiye bağlamaz ([Accounts](docs/PROTOCOL.md#accounts)).
- **Kendi kendine işlem engelleme hesap başınadır.** Firma ya da trader grubu başına değildir; bir grup, emir düğümünün düzeninde bilinçli bir değişiklik gerektirir ([ADR 0004](docs/adr/0004-self-trade-prevention.md)).
- **Miktar düşüren değişiklikler pozisyon limitini aşabilir.** Dolumlarla yarışan, miktarı düşüren bir değişiklik, maruziyeti en fazla o aralıkta dolan lot kadar limitin üzerine çıkarabilir; bu aşım birikmez ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).
- **REST yalnızca anlık raporları görür.** Bir REST yanıtı, isteğinin ürettiği raporları taşır; bekleyen bir REST emrinin sonraki dolumları yalnızca bir WebSocket oturumuna iletilir.
- **Kıyaslamalar meşgul bir masaüstünden.** İş parçacıkları çekirdeğe sabitlenmemişti ve başka uygulamalar çalışıyordu, bu yüzden mutlak değerler gürültülüdür ([Kıyaslamalar](#kıyaslamalar)).
- **Prometheus yüzdelikleri ara değerlemedir.** Histogram kovaları 5 µs ile 100 ms arasındadır; `GET /stats` kesin HDR yüzdeliklerini tutar.

## Proje yapısı

```text
Tickforge/
├── crates/
│   ├── engine/            Emir defteri, eşleştirme motoru, çalışma zamanı, günlük ve anlık görüntüler
│   ├── ring/              SPSC halka tamponu
│   ├── gateway/           Axum WebSocket ve REST emir girişi, risk denetimleri, piyasa verisi dağıtımı
│   └── bots/              Piyasa yapıcı, alıcı ve balina botları
├── web/                   Next.js işlem terminali ve Playwright uçtan uca testleri
├── deploy/                Docker Compose kurulumu ve gözlemlenebilirlik yapılandırması
├── scripts/               Duman, yük testi, alev grafiği ve günlük çökme betikleri ile denetimleri
├── docs/                  Mimari, protokol, gözlemlenebilirlik, kıyaslamalar, durum, ADR'ler, ekran görüntüleri
└── .github/workflows/     CI
```

## Dokümantasyon

| Doküman | İçerik |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Sistem diyagramı, kritik yol, bileşenler, mesajlar, tasarım ilkeleri |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Ağ geçidi protokolü: REST ve WebSocket mesajları, hesaplar, işlem öncesi risk, eşleştirme kuralları, piyasa verisi akışı, boşluk kurtarma, sınırlar, günlükle yeniden başlatma |
| [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) | Metrikler, izler ve günlükler, gözlemlenebilirlik profili, kuyruk gecikmesi bulguları |
| [docs/benchmarks/results.md](docs/benchmarks/results.md) | Makine özellikleriyle yük aracı sonuçları |
| [docs/adr/0003-optimised-book.md](docs/adr/0003-optimised-book.md) | Yoğun emir defteri tasarımı, criterion kıyaslamaları, ayırma ve determinizm denetimleri |
| [docs/STATUS.md](docs/STATUS.md) | Güncel aşama, açık pull request, son CI sonucu, sonraki adım |
| [docs/adr/](docs/adr/) | Mimari karar kayıtları ve şablon |

## Katkı

Bu kişisel bir portfolyo projesidir ve şu an dışarıdan katkıya açık değildir; issue ve öneriler memnuniyetle karşılanır. Çalışma, değişiklik başına bir dal ve küçük odaklı commit'lerle yürür; bir değişiklik yalnızca CI yeşilse birleştirilir.

## Lisans

[MIT Lisansı](LICENSE) altında yayımlanmıştır.
