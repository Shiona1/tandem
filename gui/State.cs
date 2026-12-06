// Snapshot model for the control API plus Russian formatting helpers.
// Every field is parsed defensively: an unknown engine version must not crash
// the window, it should simply show less information.

using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.IO;

namespace Tandem
{
    internal sealed class PeerRecord
    {
        public string DeviceId = "";
        public string Name = "";
        public string Role = "";
        public string Host = "";
        public string Addr = "";
        public string Fingerprint = "";
        public string Version = "";
        public int Port;
        public long LastSeenMs;
        public bool Trusted;
        public bool Connected;
        public bool PairingOpen;
    }

    internal sealed class PendingRecord
    {
        public string DeviceId = "";
        public string Name = "";
        public string Addr = "";
        public string Fingerprint = "";
        public long RequestedAtMs;
    }

    internal sealed class TransferRecord
    {
        public long Id;
        public string Direction = "";
        public long Files;
        public long TotalBytes;
        public long Transferred;
        public string Status = "";
        public string Detail = "";
    }

    internal sealed class DragRecord
    {
        public bool Active;
        public long Files;
        public long TotalBytes;
        public string Phase = "";
    }

    internal sealed class Snapshot
    {
        public bool HasData;
        public string Role = "primary";
        public string DeviceName = "";
        public string Version = "";
        public string Platform = "";
        public string Status = "";
        public string LayoutSide = "right";
        public bool Captured;
        public long ClipboardEvents;
        public long? RttMs;
        public int Monitors;
        public string Desktop = "";
        public long StartedAtMs;
        public string LastError;
        public string PairingCode;
        public long PairingSecondsLeft;
        public PeerRecord Peer;
        public List<PeerRecord> Discovered = new List<PeerRecord>();
        public List<PeerRecord> Trusted = new List<PeerRecord>();
        public PendingRecord Pending;
        public List<TransferRecord> Transfers = new List<TransferRecord>();
        public DragRecord Drag;
        /// <summary>True when the engine reports an active session.</summary>
        public bool Connected
        {
            get { return Peer != null; }
        }
    }

    /// <summary>Defensive accessors for the JavaScriptSerializer object graph.</summary>
    internal static class Js
    {
        public static Dictionary<string, object> Dict(object value)
        {
            Dictionary<string, object> dict = value as Dictionary<string, object>;
            return dict;
        }

        public static Dictionary<string, object> Dict(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return null;
            object value;
            if (!parent.TryGetValue(key, out value)) return null;
            return value as Dictionary<string, object>;
        }

        public static List<object> List(object value)
        {
            List<object> items = new List<object>();
            if (value == null) return items;
            IEnumerable sequence = value as IEnumerable;
            if (sequence == null || value is string) return items;
            foreach (object item in sequence) items.Add(item);
            return items;
        }

        public static List<object> List(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return new List<object>();
            object value;
            if (!parent.TryGetValue(key, out value)) return new List<object>();
            return List(value);
        }

        public static string Str(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return "";
            object value;
            if (!parent.TryGetValue(key, out value) || value == null) return "";
            return value.ToString();
        }

        public static string Str(Dictionary<string, object> parent, string key, string fallback)
        {
            string value = Str(parent, key);
            return string.IsNullOrEmpty(value) ? fallback : value;
        }

        public static long Long(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return 0;
            object value;
            if (!parent.TryGetValue(key, out value) || value == null) return 0;
            return LongOf(value);
        }

        public static long LongOf(object value)
        {
            if (value == null) return 0;
            try { return Convert.ToInt64(value, CultureInfo.InvariantCulture); }
            catch (Exception error)
            {
                if (!numericWarningShown)
                {
                    numericWarningShown = true;
                    LogStore.Shared.Append("snapshot: a numeric field was not a number: " + Errors.Describe(error));
                }
                return 0;
            }
        }

        private static bool numericWarningShown;

        public static bool Bool(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return false;
            object value;
            if (!parent.TryGetValue(key, out value) || value == null) return false;
            if (value is bool) return (bool)value;
            string text = value.ToString();
            return string.Equals(text, "true", StringComparison.OrdinalIgnoreCase) || text == "1";
        }

        public static bool NullableBool(Dictionary<string, object> parent, string key, out bool result)
        {
            result = false;
            if (parent == null) return false;
            object value;
            if (!parent.TryGetValue(key, out value) || value == null) return false;
            result = Bool(parent, key);
            return true;
        }

        public static bool Has(Dictionary<string, object> parent, string key)
        {
            if (parent == null) return false;
            object value;
            return parent.TryGetValue(key, out value) && value != null;
        }
    }

    internal static class SnapshotParser
    {
        public static Snapshot Parse(Dictionary<string, object> root)
        {
            if (root == null) return null;
            Dictionary<string, object> state = Js.Dict(root, "state");
            if (state == null) return null;

            Snapshot snapshot = new Snapshot();
            snapshot.HasData = true;
            snapshot.Role = Js.Str(state, "role", "primary");
            snapshot.DeviceName = Js.Str(state, "device_name");
            snapshot.Version = Js.Str(state, "version");
            snapshot.Platform = Js.Str(state, "platform");
            snapshot.Status = Js.Str(state, "status");
            snapshot.LayoutSide = Js.Str(state, "layout_side", "right");
            snapshot.Captured = Js.Bool(state, "captured");
            snapshot.ClipboardEvents = Js.Long(state, "clipboard_events");
            snapshot.Monitors = (int)Js.Long(state, "monitors");
            snapshot.Desktop = Js.Str(state, "desktop");
            snapshot.StartedAtMs = Js.Long(state, "started_at_ms");
            snapshot.LastError = Js.Str(state, "last_error");
            if (snapshot.LastError != null && snapshot.LastError.Length == 0) snapshot.LastError = null;
            snapshot.PairingSecondsLeft = Js.Long(state, "pairing_seconds_left");
            if (Js.Has(state, "pairing_code")) snapshot.PairingCode = Js.Str(state, "pairing_code");
            if (Js.Has(state, "rtt_ms")) snapshot.RttMs = Js.Long(state, "rtt_ms");

            Dictionary<string, object> peer = Js.Dict(state, "peer");
            if (peer != null)
            {
                snapshot.Peer = new PeerRecord();
                snapshot.Peer.Name = Js.Str(peer, "name");
                snapshot.Peer.Addr = Js.Str(peer, "addr");
                snapshot.Peer.DeviceId = Js.Str(peer, "device_id");
                snapshot.Peer.Fingerprint = Js.Str(peer, "fingerprint");
            }

            foreach (object item in Js.List(state, "discovered"))
            {
                Dictionary<string, object> entry = Js.Dict(item);
                if (entry == null) continue;
                PeerRecord record = new PeerRecord();
                record.DeviceId = Js.Str(entry, "device_id");
                record.Name = Js.Str(entry, "name", "Компьютер");
                record.Role = Js.Str(entry, "role");
                record.Host = Js.Str(entry, "host");
                record.Port = (int)Js.Long(entry, "port");
                record.Fingerprint = Js.Str(entry, "fingerprint");
                record.Version = Js.Str(entry, "version");
                record.LastSeenMs = Js.Long(entry, "last_seen_ms");
                record.Trusted = Js.Bool(entry, "trusted");
                record.PairingOpen = Js.Bool(entry, "pairing_open");
                record.Connected = Js.Bool(entry, "connected");
                snapshot.Discovered.Add(record);
            }

            foreach (object item in Js.List(state, "trusted"))
            {
                Dictionary<string, object> entry = Js.Dict(item);
                if (entry == null) continue;
                PeerRecord record = new PeerRecord();
                record.DeviceId = Js.Str(entry, "device_id");
                record.Name = Js.Str(entry, "name", "Компьютер");
                record.Host = Js.Str(entry, "host");
                record.Port = (int)Js.Long(entry, "port");
                record.Fingerprint = Js.Str(entry, "fingerprint");
                record.LastSeenMs = Js.Long(entry, "last_seen_ms");
                record.Connected = Js.Bool(entry, "connected");
                record.Trusted = true;
                snapshot.Trusted.Add(record);
            }

            Dictionary<string, object> pending = Js.Dict(state, "pending_pairing");
            if (pending != null)
            {
                PendingRecord record = new PendingRecord();
                record.DeviceId = Js.Str(pending, "device_id");
                record.Name = Js.Str(pending, "name", "Компьютер");
                record.Addr = Js.Str(pending, "addr");
                record.Fingerprint = Js.Str(pending, "fingerprint");
                record.RequestedAtMs = Js.Long(pending, "requested_at_ms");
                snapshot.Pending = record;
            }

            foreach (object item in Js.List(state, "transfers"))
            {
                Dictionary<string, object> entry = Js.Dict(item);
                if (entry == null) continue;
                TransferRecord record = new TransferRecord();
                record.Id = Js.Long(entry, "id");
                record.Direction = Js.Str(entry, "direction");
                record.Files = Js.Long(entry, "files");
                record.TotalBytes = Js.Long(entry, "total_bytes");
                record.Transferred = Js.Long(entry, "transferred");
                record.Status = Js.Str(entry, "status");
                record.Detail = Js.Str(entry, "detail");
                snapshot.Transfers.Add(record);
            }

            Dictionary<string, object> drag = Js.Dict(state, "drag");
            if (drag != null)
            {
                DragRecord record = new DragRecord();
                record.Active = Js.Bool(drag, "active");
                record.Files = Js.Long(drag, "files");
                record.TotalBytes = Js.Long(drag, "total_bytes");
                record.Phase = Js.Str(drag, "phase");
                snapshot.Drag = record;
            }

            return snapshot;
        }
    }

    /// <summary>Russian user-facing strings and value formatting.</summary>
    internal static class Fmt
    {
        /// <summary>UNIX milliseconds; DateTimeOffset.UnixEpoch is not in .NET 4.0.</summary>
        public static long NowMs()
        {
            return (long)(DateTime.UtcNow - new DateTime(1970, 1, 1, 0, 0, 0, DateTimeKind.Utc)).TotalMilliseconds;
        }

        /// <summary>Engine status, shortened for the hero card.</summary>
        public static string Status(string status, Snapshot snapshot)
        {
            if (snapshot != null && snapshot.Captured) return "Управление";
            if (status == null) status = "";
            if (status == "starting") return "Запускаю движок…";
            if (status == "listening for a peer") return "Ожидание";
            if (status == "connected" || status.StartsWith("connected to ", StringComparison.OrdinalIgnoreCase)) return "Подключено";
            if (status.StartsWith("controlling ", StringComparison.OrdinalIgnoreCase)) return "Управление";
            if (status.StartsWith("reconnect", StringComparison.OrdinalIgnoreCase)) return "Переподключение…";
            if (status.StartsWith("переподключение", StringComparison.OrdinalIgnoreCase)) return "Переподключение…";
            if (status == "disconnected" || status == "idle" || status == "не подключено") return "Не подключено";
            if (status.StartsWith("подключение к ", StringComparison.OrdinalIgnoreCase)) return "Подключение…";
            if (status.StartsWith("подключено к ", StringComparison.OrdinalIgnoreCase)) return "Подключено";
            if (status.StartsWith("запрос сопряжения", StringComparison.OrdinalIgnoreCase)) return "Ожидаем подтверждения";
            if (status.IndexOf("управляет курсором", StringComparison.OrdinalIgnoreCase) >= 0) return "Управление";
            if (status.StartsWith("требуется повторное", StringComparison.OrdinalIgnoreCase)) return "Нужно сопряжение";
            if (status.Length == 0) return "Ожидание";
            return status;
        }

        /// <summary>Secondary line under the hero status.</summary>
        public static string PeerLine(Snapshot snapshot, bool awaiting)
        {
            if (snapshot == null) return "Это займёт пару секунд";
            if (snapshot.Peer != null)
            {
                string name = snapshot.Peer.Name;
                if (string.IsNullOrEmpty(name)) name = "Второй компьютер";
                if (!string.IsNullOrEmpty(snapshot.Peer.Addr)) return name + " · " + snapshot.Peer.Addr;
                return name;
            }
            if (awaiting) return "Подтвердите подключение на втором компьютере";

            string status = snapshot.Status == null ? "" : snapshot.Status;
            if (status.StartsWith("запрос сопряжения с ", StringComparison.OrdinalIgnoreCase))
            {
                return "Подтвердите подключение на " + status.Substring("запрос сопряжения с ".Length);
            }
            if (status.StartsWith("подключение к ", StringComparison.OrdinalIgnoreCase))
                return "Устанавливаю защищённое соединение";
            if (status.StartsWith("переподключение", StringComparison.OrdinalIgnoreCase))
                return "Соединение прервано, пробую снова";
            if (status.StartsWith("требуется повторное", StringComparison.OrdinalIgnoreCase))
                return "Откройте «Устройства» и запросите доступ заново";
            if (snapshot.Role == "secondary") return "Выберите компьютер в разделе «Устройства»";
            return "Запустите Tandem на втором компьютере";
        }

        public static string Bytes(long bytes)
        {
            if (bytes < 0) bytes = 0;
            if (bytes < 1024) return bytes.ToString(CultureInfo.InvariantCulture) + " Б";
            double value = bytes;
            string unit = "Б";
            if (value >= 1024) { value /= 1024; unit = "КБ"; }
            if (value >= 1024) { value /= 1024; unit = "МБ"; }
            if (value >= 1024) { value /= 1024; unit = "ГБ"; }
            if (value >= 1024) { value /= 1024; unit = "ТБ"; }
            string number = value.ToString(value >= 100 ? "0" : (value >= 10 ? "0.#" : "0.##"), CultureInfo.InvariantCulture);
            return number.Replace('.', ',') + " " + unit;
        }

        public static string LastSeen(long lastSeenMs)
        {
            if (lastSeenMs <= 0) return "не в сети";
            long now = NowMs();
            long delta = now - lastSeenMs;
            if (delta < 0) delta = 0;
            if (delta < 10000) return "только что";
            if (delta < 60000) return (delta / 1000) + " с назад";
            if (delta < 3600000) return (delta / 60000) + " мин назад";
            if (delta < 86400000) return (delta / 3600000) + " ч назад";
            long days = delta / 86400000;
            return days + " " + Plural(days, "день", "дня", "дней") + " назад";
        }

        /// <summary>File count with correct Russian plural.</summary>
        public static string FileCount(long count)
        {
            return count + " " + Plural(count, "файл", "файла", "файлов");
        }

        public static string Plural(long count, string one, string few, string many)
        {
            long mod100 = count % 100;
            long mod10 = count % 10;
            if (mod100 >= 11 && mod100 <= 14) return many;
            if (mod10 == 1) return one;
            if (mod10 >= 2 && mod10 <= 4) return few;
            return many;
        }

        public static string Uptime(long startedAtMs)
        {
            if (startedAtMs <= 0) return "";
            long now = NowMs();
            long seconds = (now - startedAtMs) / 1000;
            if (seconds < 0) seconds = 0;
            long hours = seconds / 3600;
            long minutes = (seconds % 3600) / 60;
            long secs = seconds % 60;
            if (hours > 0) return string.Format("{0}:{1:00}:{2:00}", hours, minutes, secs);
            return string.Format("{0}:{1:00}", minutes, secs);
        }

        /// <summary>Human session length: "40 мин 23 с" instead of a clock.</summary>
        public static string Session(long startedAtMs)
        {
            if (startedAtMs <= 0) return "";
            long now = NowMs();
            long seconds = (now - startedAtMs) / 1000;
            if (seconds < 0) seconds = 0;
            long hours = seconds / 3600;
            long minutes = (seconds % 3600) / 60;
            long secs = seconds % 60;
            if (hours > 0) return hours + " ч " + minutes + " мин";
            if (minutes > 0) return secs > 0 ? minutes + " мин " + secs + " с" : minutes + " мин";
            return secs + " с";
        }

        public static string TransferDirection(string direction)
        {
            if (string.Equals(direction, "receive", StringComparison.OrdinalIgnoreCase)) return "Получение";
            return "Отправка";
        }

        public static string TransferStatus(TransferRecord transfer)
        {
            if (transfer == null) return "";
            string status = transfer.Status == null ? "" : transfer.Status.ToLowerInvariant();
            if (status == "done") return "Готово";
            if (status == "failed") return "Ошибка";
            if (status == "active") return "Передаётся";
            if (status == "pending") return "В очереди";
            return transfer.Status;
        }

        public static int Percent(TransferRecord transfer)
        {
            if (transfer == null || transfer.TotalBytes <= 0) return 0;
            if (transfer.Transferred >= transfer.TotalBytes) return 100;
            int percent = (int)(transfer.Transferred * 100 / transfer.TotalBytes);
            if (percent < 0) percent = 0;
            if (percent > 100) percent = 100;
            return percent;
        }

        /// <summary>Maps engine English errors to a calm Russian sentence.</summary>
        public static string Error(string english)
        {
            if (string.IsNullOrEmpty(english)) return "Не удалось выполнить действие. Попробуйте ещё раз.";
            bool cyrillic = false;
            foreach (char c in english)
            {
                if (c >= '\u0400' && c <= '\u04FF') { cyrillic = true; break; }
            }
            if (cyrillic) return english;
            string text = english.ToLowerInvariant();
            if (text.IndexOf("protocol version", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("protocol mismatch", StringComparison.Ordinal) >= 0)
                return "Версии Tandem на компьютерах разные. Обновите приложение на обоих ПК.";
            if (text.IndexOf("connection refused", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("actively refused", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("tcp connect", StringComparison.Ordinal) >= 0)
                return "Компьютер не отвечает. Проверьте, что Tandem запущен и firewall разрешает частную сеть.";
            if (text.IndexOf("fingerprint mismatch", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("fingerprint does not match", StringComparison.Ordinal) >= 0)
                return "Сертификат компьютера изменился. Удалите его из доверенных и сопрягите заново.";
            if (text.IndexOf("unauthorized", StringComparison.Ordinal) >= 0)
                return "Приложение не авторизовано. Перезапустите движок.";
            if (text.IndexOf("only available on the primary", StringComparison.Ordinal) >= 0)
                return "Это действие доступно только на главном компьютере.";
            if (text.IndexOf("only available on the secondary", StringComparison.Ordinal) >= 0)
                return "Это действие выполняет второй компьютер.";
            if (text.IndexOf("pairing approval", StringComparison.Ordinal) >= 0)
                return "Подтверждение доступно только на главном компьютере.";
            if (text.IndexOf("pairing codes", StringComparison.Ordinal) >= 0)
                return "Код сопряжения доступен только на главном компьютере.";
            if (text.IndexOf("pairing is disabled", StringComparison.Ordinal) >= 0)
                return "Сопряжение выключено в настройках движка.";
            if (text.IndexOf("device_id required", StringComparison.Ordinal) >= 0)
                return "Выберите компьютер из списка рядом.";
            if (text.IndexOf("fingerprint required", StringComparison.Ordinal) >= 0)
                return "Сначала проверьте и подтвердите отпечаток компьютера.";
            if (text.IndexOf("pairing_denied", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("pairing denied", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("pairing was not approved", StringComparison.Ordinal) >= 0)
                return "Главный компьютер отклонил подключение.";
            if (text.IndexOf("probe is only available on the secondary", StringComparison.Ordinal) >= 0)
                return "Ввести адрес можно только на втором компьютере.";
            if (text.IndexOf("connect is only available on the secondary", StringComparison.Ordinal) >= 0)
                return "Подключение по адресу доступно только на втором компьютере.";
            if (text.IndexOf("cannot connect to this device", StringComparison.Ordinal) >= 0)
                return "Этот адрес принадлежит этому компьютеру.";
            if (text.IndexOf("host and port are required", StringComparison.Ordinal) >= 0)
                return "Укажите адрес и порт главного компьютера.";
            if (text.IndexOf("pairing request", StringComparison.Ordinal) >= 0 &&
                text.IndexOf("timed out", StringComparison.Ordinal) >= 0)
                return "Второй компьютер не подтвердил запрос. Попробуйте снова.";
            if (text.IndexOf("secondary controller", StringComparison.Ordinal) >= 0)
                return "Второй компьютер не готов. Перезапустите движок.";
            if (text.IndexOf("no pending pairing", StringComparison.Ordinal) >= 0)
                return "Запрос сопряжения уже неактуален.";
            if (text.IndexOf("primary owns the screen side", StringComparison.Ordinal) >= 0 ||
                text.IndexOf("change the layout on the primary", StringComparison.Ordinal) >= 0)
                return "Расположение экранов задаётся на главном компьютере.";
            if (text.IndexOf("unknown side", StringComparison.Ordinal) >= 0)
                return "Не удалось сохранить расположение экранов.";
            if (text.IndexOf("unknown command", StringComparison.Ordinal) >= 0)
                return "Эта версия движка не поддерживает действие. Обновите Tandem.";
            if (text.IndexOf("no peer connected", StringComparison.Ordinal) >= 0)
                return "Нет подключённого компьютера.";
            if (text.IndexOf("do not exist", StringComparison.Ordinal) >= 0)
                return "Один или несколько файлов не найдены.";
            if (text.IndexOf("no paths", StringComparison.Ordinal) >= 0)
                return "Не выбрано ни одного файла.";
            if (text.IndexOf("unknown device", StringComparison.Ordinal) >= 0)
                return "Компьютер не найден среди доверенных.";
            if (text.IndexOf("session is closing", StringComparison.Ordinal) >= 0)
                return "Сеанс завершается. Попробуйте ещё раз.";
            if (text.IndexOf("timed out", StringComparison.Ordinal) >= 0)
                return "Движок не ответил вовремя. Попробуйте ещё раз.";
            return "Не удалось выполнить действие. Проверьте журнал диагностики.";
        }
    }
}
