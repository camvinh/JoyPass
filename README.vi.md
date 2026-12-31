# JoyPass

[English](README.md) | [简体中文](README.zh-CN.md) | **Tiếng Việt**

**Một bộ bàn phím và chuột cho mọi máy tính Windows của bạn.**

JoyPass giúp nhiều máy tính trong cùng mạng nội bộ dùng chung bàn phím và chuột. Đưa chuột qua mép màn hình, chuột sẽ sang máy bên cạnh và bàn phím đi theo. Bạn có thể sao chép ở máy này rồi dán ở máy kia, hoặc kéo tệp thẳng qua mép màn hình.

JoyPass chỉ là một tệp `.exe`, viết bằng Rust. Không cần cài đặt, không cần tài khoản, không qua máy chủ đám mây.

## Tính năng

- **Chuyển máy qua mép màn hình.** Tối đa 16 máy, mỗi máy tối đa 8 màn hình, sắp xếp đúng như trên bàn của bạn.
- **Chung bộ nhớ tạm.** Văn bản, văn bản có định dạng, nội dung web, hình ảnh, tệp và thư mục.
- **Kéo thả giữa các máy.** Kéo nội dung qua mép màn hình rồi thả ở máy kia.
- **Chuyển theo hướng nhìn (thử nghiệm, không bắt buộc).** Camera nhận biết bạn đang quay về máy nào và chuyển bàn phím, chuột sang máy đó. Hình ảnh chỉ xử lý trên máy có camera, không lưu, không gửi đi.
- **Mã hóa.** Thao tác phím và chuột, bộ nhớ tạm và tệp đều được mã hóa bằng giao thức Noise (`NNpsk0`, X25519, ChaCha20-Poly1305). Không có mã ghép nối thì không kết nối được.
- **Chịu được gián đoạn ngắn.** Sau 2,5 giây không có phản hồi, mọi phím được nhả. Sau 5 giây, quyền điều khiển trở về máy chính. JoyPass sẽ tự kết nối lại.
- **Sáu ngôn ngữ giao diện.** Tiếng Việt, tiếng Anh, tiếng Trung giản thể, tiếng Trung phồn thể, tiếng Nhật và tiếng Hàn.

## Bắt đầu nhanh

Tất cả các máy phải ở trong cùng một mạng nội bộ.

1. Tải `joypass.exe` từ [Releases](https://github.com/camvinh/JoyPass/releases/latest) rồi chép vào từng máy. Bạn cũng có thể [tự biên dịch](#biên-dịch).
2. Mở JoyPass trên máy cắm bàn phím và chuột. Chọn **Có, điều khiển từ máy này**. Đây là máy chính.
3. Nếu Tường lửa Windows hỏi, hãy bấm **Cho phép**. Nếu không, các máy khác không kết nối được.
4. Mở JoyPass trên các máy còn lại. Chọn **Không, để máy khác điều khiển**, rồi nhập mã ghép nối hiển thị trên máy chính.
5. Trên máy chính, kéo các màn hình về đúng vị trí thực tế.

Nhấn `Ctrl+Alt+Home` bất cứ lúc nào để đưa bàn phím và chuột về máy chính.

Khi đóng cửa sổ, JoyPass vẫn chạy ở khu vực thông báo. Muốn thoát hẳn, bấm chuột phải vào biểu tượng rồi chọn **Thoát**.

## Chuyển theo hướng nhìn

Tính năng này mặc định tắt. Máy chính phải dùng JoyPass 0.7 trở lên và ít nhất một máy phải có camera.

1. Trên máy chính, mở phần cài đặt **Chuyển theo hướng nhìn** và bật **Nhìn máy nào thì chuyển sang máy đó**.
2. Trên mỗi máy có camera, bật **Dùng camera của máy này**.
3. Bấm **Ghi** rồi làm theo âm báo để ghi hướng của từng màn hình cần ghi.

JoyPass dựa vào hướng của đầu, không nhận ra khi bạn chỉ đảo mắt. Các màn hình đặt quá gần nhau có thể bị nhầm. Không nên bật khi nhiều người dùng chung các máy.

## Giới hạn

- **Cửa sổ quản trị.** Muốn dùng được, hãy bật **Chạy với quyền quản trị** trên cả hai máy rồi mở lại JoyPass. Tùy chọn này mặc định bật. Không thể thả nội dung vào cửa sổ quản trị.
- **Màn hình khóa và hộp thoại UAC.** Mặc định không điều khiển được. Một tùy chọn trên máy phụ sẽ cài dịch vụ hệ thống để cho phép việc này. Hãy tắt tùy chọn trước khi xóa JoyPass, nếu không dịch vụ vẫn còn trên máy.
- Không chuyển tiếp được `Ctrl+Alt+Del` và `Win+L`.
- Tệp có tổng dung lượng đến 200 MB được gửi trước. Tệp lớn hơn chỉ được gửi khi bạn dán hoặc thả, và chỉ một số phần mềm như File Explorer nhận được.
- Nhật ký và chú thích trong mã nguồn viết bằng tiếng Trung.

## Bảo mật

- Tất cả các máy dùng chung một mã ghép nối. Người có mã có thể giả làm máy chính, hoặc giả làm máy phụ để nhận những gì bạn gõ. Hãy giữ mã như mật khẩu và chỉ kết nối máy bạn tin tưởng.
- Nếu nghi mã bị lộ, bấm **Mã mới** trên máy chính. Mã cũ mất hiệu lực ngay.
- Khi JoyPass chạy với quyền quản trị, máy chính đã ghép nối cũng điều khiển được các cửa sổ quản trị. Một chương trình thường trên máy đó, nếu sửa cài đặt hoặc thư mục của JoyPass, có thể lợi dụng để lấy quyền quản trị. Nếu không cần, hãy tắt **Chạy với quyền quản trị**.
- Khi bật tùy chọn màn hình khóa, người điều khiển máy chính có thể gõ trên màn hình khóa và bấm **Có** trong hộp thoại UAC.
- Tệp cài đặt `%APPDATA%\JoyPass\config.json` có chứa mã ghép nối. Hãy xóa mã trước khi chia sẻ tệp này.
- Nhật ký không ghi lại phím bạn gõ.
- JoyPass dùng TCP 24850 để kết nối và UDP 24850 để tìm máy. Chỉ cần cho phép trên máy chính.

## Biên dịch

Cần có Windows và Rust, không cần Visual Studio.

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu --component llvm-tools
rustup override set stable-x86_64-pc-windows-gnu
```

Quá trình biên dịch cần `llvm-dlltool.exe`, là bản sao đổi tên của `llvm-ar.exe`:

```powershell
Copy-Item "$(rustc --print sysroot)\lib\rustlib\x86_64-pc-windows-gnu\bin\llvm-ar.exe" "$env:USERPROFILE\.cargo\bin\llvm-dlltool.exe"
```

```powershell
cargo build --release
```

Kết quả là `target\release\joypass.exe`. Để chạy kiểm thử:

```powershell
cargo test
```

## Giấy phép

JoyPass phát hành theo [Giấy phép MIT](LICENSE).

Các mô hình khuôn mặt đi kèm có giấy phép riêng: YuNet (MIT) và MediaPipe face landmarks (Apache 2.0). Xem [assets/gaze/LICENSES.txt](assets/gaze/LICENSES.txt).
