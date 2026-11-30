# Rencana Fitur Filestasher

Daftar ide fitur setelah rilis 0.4.0, diurutkan menurut prioritas. Setiap butir
menyebut alasan, bagian kode yang disentuh, dan perkiraan ukuran pekerjaan
(S = beberapa jam, M = 1–2 hari, L = lebih dari itu).

Tandai `[x]` saat selesai. Prioritas 1 selesai di cabang `feat/priority-1`.

## Prioritas 1 — menutup celah yang sudah diakui di README

- [x] **Copy / move di sisi server** (M)
  README menyebut ini belum ada. Tambah `Remote::copy` dan `Remote::move_to`.
  S3: `CopyObject` (logikanya sudah ada di `s3::rename`, `src/s3.rs:432`).
  SFTP/FTP: move = rename; copy = unduh lalu unggah lewat `remote::pump`.
  UI: Ctrl+C / Ctrl+X / Ctrl+V dan menu klik kanan, juga antar-tab.

- [x] **Presigned URL untuk S3** (S)
  Menu klik kanan "Copy share link" dengan pilihan masa berlaku (1 jam,
  1 hari, 7 hari). `aws-sdk-s3` sudah punya presigning, tanpa dependensi baru.
  Sembunyikan menu ini di tab SFTP/FTP.

- [x] **Operasi berkas di panel lokal** (S)
  Rename, hapus, dan folder baru di panel lokal. Sekarang hanya ada di sisi
  server. Pakai ulang dialog konfirmasi dan dialog rename yang ada.

- [x] **Buat / hapus bucket** (S)
  Tombol di tampilan daftar bucket. Hapus hanya untuk bucket kosong, dengan
  konfirmasi yang meminta nama bucket diketik ulang.

- [x] **FTPS** (S)
  `suppaftp` punya fitur TLS; aktifkan dan tambah pilihan "FTP over TLS" di
  form server. Menghapus peringatan keamanan terbesar di README.

- [x] **ssh-agent dan keyboard-interactive** (M)
  README menyebut keduanya belum didukung. Tambah ke `sftp::authenticate`
  (`src/sftp.rs:120`): coba agent dulu, lalu key file, lalu password. Dialog
  kecil untuk kode OTP.

## Prioritas 2 — transfer lebih cepat dan lebih bisa diandalkan

- [x] **Transfer paralel** (M)
  `Transfer::run` (`src/transfer.rs`) menjalankan 4 berkas sekaligus untuk
  S3 dan SFTP, `s3::upload_parts` mengirim 4 part sekaligus. FTP tetap 1
  karena satu koneksi transfer dikunci per `Conn`. Tes S3 terintegrasi
  `s3_parallel_round_trip_and_cancel` (ignored) menunggu server S3.

- [x] **Batalkan multipart saat Cancel** (S)
  Abort sudah dipanggil saat upload gagal (`src/s3.rs:327`) tetapi tidak saat
  dibatalkan — lihat catatan di `Transfer::discard_partial`
  (`src/main.rs:197`). Part yatim menambah biaya penyimpanan.

- [ ] **Panel antrean transfer** (L)
  Sekarang hanya ada satu progress bar dan `CANCEL` global yang menghentikan
  semua transfer. Buat panel daftar transfer: progres per berkas, batal per
  transfer, dan "Retry failed" untuk berkas yang gagal (daftarnya sudah ada di
  `Outcome::failed`).

- [x] **Lewati berkas yang tidak berubah** (S)
  Di dialog konflik, tambah pilihan "Skip if same size and newer" selain
  overwrite / skip. Dasar untuk fitur sinkronisasi di bawah.

- [ ] **Lanjutkan unduhan yang terputus** (M)
  Unduh ke `nama.part`, lanjutkan dengan HTTP Range (S3) atau offset
  (SFTP/FTP `REST`), ganti nama setelah selesai.

- [x] **Content-Type saat upload S3** (S)
  `upload_file` tidak mengisi `content_type`, jadi berkas tersaji sebagai
  `application/octet-stream`. Tebak dari ekstensi (`mime_guess`). Penting
  untuk bucket yang melayani situs statis.

## Prioritas 3 — navigasi dan informasi

- [ ] **Dialog Properties** (M)
  S3: `HeadObject` — ukuran, ETag, content-type, storage class, metadata;
  metadata dan content-type bisa diubah. SFTP: permission (chmod), pemilik.
  Untuk folder: hitung jumlah berkas dan total ukuran lewat `list_all`.

- [ ] **Bookmark dan riwayat lokasi** (M)
  Tombol back/forward per tab, dan bookmark per server yang disimpan di
  `servers.toml`. Lokasi terakhir tiap server dibuka lagi saat connect.

- [ ] **Pencarian rekursif** (M)
  Pencarian sekarang hanya di folder aktif. Tambah mode "termasuk subfolder"
  memakai `list_all`, dengan hasil mengalir dan bisa dibatalkan.

- [x] **Tombol tampil/sembunyi berkas tersembunyi** (S)
  0.4.0 selalu menampilkan dotfile dengan warna redup. Tambah toggle (Ctrl+H)
  dan simpan pilihannya.

- [x] **Pratinjau lebih banyak tipe** (S)
  Tampilan baca-saja untuk teks di atas 2 MB (potongan awal), dan SVG. Tombol
  berikutnya/sebelumnya di pratinjau gambar.

## Prioritas 4 — fitur besar

- [ ] **Bandingkan dan sinkronkan folder** (L)
  Bandingkan folder lokal dengan folder server (ukuran + waktu ubah), tampilkan
  selisihnya, lalu unggah/unduh hanya yang berbeda. Opsi hapus berkas yang
  tidak ada di sumber, selalu dengan pratinjau dulu.

- [ ] **Simpan rahasia di keyring OS** (M)
  `servers.key` berada di folder yang sama dengan `servers.toml`, jadi siapa
  pun yang bisa membaca folder itu bisa mendekripsi. Simpan kunci di Secret
  Service / Keychain / Credential Manager (crate `keyring`), dengan berkas
  kunci sebagai cadangan bila keyring tidak tersedia.

- [ ] **Versi objek S3** (M)
  Untuk bucket dengan versioning: lihat daftar versi sebuah objek, unduh atau
  pulihkan versi lama, hapus versi tertentu.

- [ ] **Drag and drop dari aplikasi lain** (L, berisiko)
  Seret berkas dari file manager OS ke daftar server. Periksa dulu dukungan
  Slint 1.19 untuk drop eksternal; bila belum ada, tunda.

## Penunjang (bukan fitur, tetapi mempermudah semua di atas)

- [x] **Pecah `src/main.rs`** (M) — dari 3776 baris menjadi 1559. Kini
  ada `transfer.rs`, `viewer.rs` (pratinjau + editor), `local.rs`,
  `servers.rs`, dan `sort.rs`; `main.rs` tinggal state, tab dan navigasi,
  drag and drop, bucket, share/copy/move, dan `main()`.
- [ ] **Tes integrasi S3 di CI** (M) — README menyebut operasi S3 diuji
  manual. Jalankan MinIO di GitHub Actions; SFTP dan FTP sudah punya tes
  round-trip.
- [x] **Build macOS di rilis** (S) — `release.yml` hanya membuat Linux dan
  Windows, padahal README mendokumentasikan path konfigurasi macOS.

## Urutan yang disarankan

1. Batalkan multipart saat Cancel, Content-Type, presigned URL — kecil,
   langsung terasa.
2. Copy/move dan operasi panel lokal — menutup celah paling terlihat.
3. Pecah `main.rs`, lalu transfer paralel dan panel antrean.
4. FTPS, ssh-agent, keyring — keamanan.
5. Sinkronisasi folder, setelah "lewati yang tidak berubah" ada.
