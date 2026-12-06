// In-memory demo state for screenshots and UI review. It never touches the
// engine, the registry or %APPDATA%; --demo is a development flag only.

using System;
using System.Collections.Generic;
using System.IO;

namespace Tandem
{
    internal sealed class DemoEngine
    {
        private readonly Snapshot state;
        private int tick;
        private int transferSeed = 20;

        public DemoEngine(bool secondary)
            : this(secondary, "")
        {
        }

        public DemoEngine(bool secondary, string emptyMode)
        {
            state = Build(secondary, emptyMode);
        }

        public Snapshot Current
        {
            get { return state; }
        }

        public void Tick()
        {
            tick++;
            if (tick % 10 == 0) state.ClipboardEvents++;
            if (tick % 3 == 0 && state.RttMs.HasValue)
            {
                state.RttMs = 2 + (tick % 4 == 0 ? 1 : 0);
            }
            if (state.PairingSecondsLeft > 0) state.PairingSecondsLeft--;
            foreach (TransferRecord transfer in state.Transfers)
            {
                if (transfer.Status != "active") continue;
                transfer.Transferred += 4600000;
                if (transfer.Transferred >= transfer.TotalBytes)
                {
                    transfer.Transferred = transfer.TotalBytes;
                    transfer.Status = "done";
                }
            }
        }

        /// <summary>Simulated control API answer.</summary>
        public ControlReply Command(string command, Dictionary<string, object> args)
        {
            ControlReply reply = new ControlReply();
            reply.Reachable = true;
            reply.Ok = true;
            reply.Data = new Dictionary<string, object>();
            reply.Data["ok"] = true;

            if (command == "approve")
            {
                if (state.Pending != null)
                {
                    string id = state.Pending.DeviceId;
                    PeerRecord trusted = new PeerRecord();
                    trusted.DeviceId = id;
                    trusted.Name = state.Pending.Name;
                    trusted.Host = HostOf(state.Pending.Addr);
                    trusted.Port = 24800;
                    trusted.Fingerprint = state.Pending.Fingerprint;
                    trusted.LastSeenMs = Fmt.NowMs();
                    trusted.Trusted = true;
                    state.Trusted.Add(trusted);
                    foreach (PeerRecord peer in state.Discovered)
                    {
                        if (peer.DeviceId == id)
                        {
                            peer.Trusted = true;
                            peer.PairingOpen = false;
                        }
                    }
                    state.Pending = null;
                }
            }
            else if (command == "deny")
            {
                if (state.Pending != null)
                {
                    string id = state.Pending.DeviceId;
                    foreach (PeerRecord peer in state.Discovered)
                    {
                        if (peer.DeviceId == id) peer.PairingOpen = false;
                    }
                    state.Pending = null;
                }
            }
            else if (command == "forget")
            {
                string id = GetString(args, "device_id");
                for (int i = state.Trusted.Count - 1; i >= 0; i--)
                {
                    if (state.Trusted[i].DeviceId == id) state.Trusted.RemoveAt(i);
                }
                foreach (PeerRecord peer in state.Discovered)
                {
                    if (peer.DeviceId == id) peer.Trusted = false;
                }
            }
            else if (command == "probe")
            {
                reply.Data["fingerprint"] = "SHA256:7f3c2a91d4b5e6f70819a2b3c4d5e6f7";
                reply.Data["name"] = "DESKTOP-B";
            }
            else if (command == "connect")
            {
                string id = GetString(args, "device_id");
                PeerRecord found = FindByDevice(id);
                if (found == null)
                {
                    // Host-only connect (manual IP): match discovery first, then
                    // simulate a peer that approves the request immediately.
                    string host = GetString(args, "host");
                    foreach (PeerRecord peer in state.Discovered)
                    {
                        if (host.Length > 0 && (peer.Host == host || peer.Name == host)) { found = peer; break; }
                    }
                    if (found == null)
                    {
                        foreach (PeerRecord peer in state.Trusted)
                        {
                            if (host.Length > 0 && (peer.Host == host || peer.Name == host)) { found = peer; break; }
                        }
                    }
                    if (found == null && host.Length > 0)
                    {
                        SetPeer("Компьютер " + host, "demo-" + host, host + ":24800", "SHA256:demo");
                        return reply;
                    }
                }
                if (found == null)
                {
                    reply.Ok = false;
                    reply.Error = "unknown device";
                    reply.Data["ok"] = false;
                    reply.Data["error"] = "unknown device";
                    return reply;
                }
                SetPeer(found.Name, found.DeviceId, AddressOf(found), found.Fingerprint);
            }
            else if (command == "disconnect")
            {
                state.Peer = null;
                state.Captured = false;
                state.Status = "не подключено";
                state.StartedAtMs = 0;
                state.RttMs = null;
                foreach (PeerRecord peer in state.Discovered) peer.Connected = false;
                foreach (PeerRecord peer in state.Trusted) peer.Connected = false;
            }
            else if (command == "layout")
            {
                string side = GetString(args, "side");
                if (side == "left" || side == "right" || side == "top" || side == "bottom")
                {
                    state.LayoutSide = side;
                    reply.Data["side"] = side;
                }
            }
            else if (command == "send")
            {
                string[] paths = PathsOf(args);
                transferSeed++;
                TransferRecord transfer = new TransferRecord();
                transfer.Id = transferSeed;
                transfer.Direction = "send";
                transfer.Files = paths.Length;
                transfer.Status = "pending";
                transfer.TotalBytes = 2400000L * Math.Max(1, paths.Length);
                transfer.Transferred = 0;
                transfer.Detail = paths.Length == 0 ? "Новая передача" :
                    Path.GetFileName(paths[0]) + (paths.Length > 1 ? " + " + (paths.Length - 1) : "");
                state.Transfers.Add(transfer);
                reply.Data["queued"] = true;
            }
            else if (command == "code")
            {
                reply.Data["code"] = state.PairingCode;
                reply.Data["expires_in"] = 300;
                state.PairingSecondsLeft = 300;
            }
            else if (command == "release")
            {
                state.Captured = false;
            }
            else if (command == "trusted")
            {
                List<object> peers = new List<object>();
                foreach (PeerRecord peer in state.Trusted)
                {
                    Dictionary<string, object> item = new Dictionary<string, object>();
                    item["device_id"] = peer.DeviceId;
                    item["name"] = peer.Name;
                    item["host"] = peer.Host;
                    item["port"] = peer.Port;
                    item["fingerprint"] = peer.Fingerprint;
                    item["last_seen_ms"] = peer.LastSeenMs;
                    item["connected"] = peer.Connected;
                    peers.Add(item);
                }
                reply.Data["peers"] = peers;
            }
            return reply;
        }

        public void Restart()
        {
            // Demo has no process to restart; keep the state for the screenshot.
        }

        /// <summary>Switches the simulated role without touching real config.</summary>
        public void SetRole(string newRole)
        {
            state.Role = newRole;
            if (newRole == "primary")
            {
                if (string.IsNullOrEmpty(state.PairingCode)) state.PairingCode = "K7QM-3XP9";
                if (state.PairingSecondsLeft == 0) state.PairingSecondsLeft = 251;
            }
            else
            {
                state.PairingCode = null;
                state.PairingSecondsLeft = 0;
            }
        }

        private PeerRecord FindByDevice(string deviceId)
        {
            foreach (PeerRecord peer in state.Discovered)
            {
                if (peer.DeviceId == deviceId) return peer;
            }
            foreach (PeerRecord peer in state.Trusted)
            {
                if (peer.DeviceId == deviceId) return peer;
            }
            return null;
        }

        private void SetPeer(string name, string deviceId, string addr, string fingerprint)
        {
            PeerRecord peer = new PeerRecord();
            peer.Name = name;
            peer.DeviceId = deviceId;
            peer.Addr = addr;
            peer.Fingerprint = fingerprint;
            state.Peer = peer;
            state.Status = "connected to " + name;
            foreach (PeerRecord item in state.Discovered)
            {
                item.Connected = item.DeviceId == deviceId;
            }
            foreach (PeerRecord item in state.Trusted)
            {
                item.Connected = item.DeviceId == deviceId;
            }
        }

        private static string AddressOf(PeerRecord peer)
        {
            if (!string.IsNullOrEmpty(peer.Addr)) return peer.Addr;
            if (peer.Port > 0) return peer.Host + ":" + peer.Port;
            return peer.Host;
        }

        private static string HostOf(string addr)
        {
            if (string.IsNullOrEmpty(addr)) return "";
            int colon = addr.IndexOf(':');
            return colon > 0 ? addr.Substring(0, colon) : addr;
        }

        private static string GetString(Dictionary<string, object> args, string key)
        {
            if (args == null) return "";
            object value;
            if (!args.TryGetValue(key, out value) || value == null) return "";
            return value.ToString();
        }

        private static string[] PathsOf(Dictionary<string, object> args)
        {
            if (args == null) return new string[0];
            object value;
            if (!args.TryGetValue("paths", out value) || value == null) return new string[0];
            string[] paths = value as string[];
            if (paths != null) return paths;
            object[] objects = value as object[];
            if (objects != null)
            {
                List<string> list = new List<string>();
                foreach (object item in objects)
                {
                    if (item != null) list.Add(item.ToString());
                }
                return list.ToArray();
            }
            return new string[0];
        }

        private static Snapshot Build(bool secondary)
        {
            return Build(secondary, "");
        }

        private static Snapshot Build(bool secondary, string emptyMode)
        {
            long now = Fmt.NowMs();
            Snapshot snapshot = new Snapshot();
            snapshot.HasData = true;
            snapshot.Role = secondary ? "secondary" : "primary";
            snapshot.DeviceName = secondary ? "DESKTOP-B" : "DESKTOP-A";
            snapshot.Version = "0.3.1";
            snapshot.Platform = "win32";
            snapshot.Status = secondary ? "connected to DESKTOP-A" : "connected to DESKTOP-B";
            snapshot.LayoutSide = "right";
            snapshot.ClipboardEvents = 12;
            snapshot.RttMs = 2;
            snapshot.Monitors = secondary ? 1 : 2;
            snapshot.Desktop = secondary ? "2560×1440" : "3840×1080";
            snapshot.StartedAtMs = now - 1000L * 60 * 40 - 23000;
            snapshot.PairingCode = secondary ? null : "K7QM-3XP9";
            snapshot.PairingSecondsLeft = secondary ? 0 : 251;

            PeerRecord peer = new PeerRecord();
            peer.Name = secondary ? "DESKTOP-A" : "DESKTOP-B";
            peer.Addr = secondary ? "192.168.1.10:24800" : "192.168.1.20:24800";
            peer.DeviceId = secondary ? "demo-device-a" : "demo-device-b";
            peer.Fingerprint = Fingerprint(secondary ? "a" : "b");
            snapshot.Peer = peer;

            PeerRecord discoveredB = new PeerRecord();
            discoveredB.DeviceId = peer.DeviceId;
            discoveredB.Name = peer.Name;
            discoveredB.Role = secondary ? "primary" : "secondary";
            discoveredB.Host = secondary ? "192.168.1.10" : "192.168.1.20";
            discoveredB.Port = 24800;
            discoveredB.Version = "0.3.1";
            discoveredB.LastSeenMs = now - 2000;
            discoveredB.Trusted = true;
            discoveredB.Connected = true;
            discoveredB.Fingerprint = peer.Fingerprint;
            snapshot.Discovered.Add(discoveredB);

            if (!secondary)
            {
                PeerRecord discoveredC = new PeerRecord();
                discoveredC.DeviceId = "demo-device-c";
                discoveredC.Name = "DESKTOP-C";
                discoveredC.Role = "secondary";
                discoveredC.Host = "192.168.1.33";
                discoveredC.Port = 24800;
                discoveredC.Version = "0.3.1";
                discoveredC.LastSeenMs = now - 4000;
                discoveredC.Trusted = false;
                discoveredC.PairingOpen = true;
                discoveredC.Fingerprint = Fingerprint("c");
                snapshot.Discovered.Add(discoveredC);
            }

            PeerRecord trustedB = new PeerRecord();
            trustedB.DeviceId = peer.DeviceId;
            trustedB.Name = peer.Name;
            trustedB.Host = secondary ? "192.168.1.10" : "192.168.1.20";
            trustedB.Port = 24800;
            trustedB.Fingerprint = peer.Fingerprint;
            trustedB.LastSeenMs = now - 2000;
            trustedB.Connected = true;
            trustedB.Trusted = true;
            snapshot.Trusted.Add(trustedB);

            if (!secondary)
            {
                PeerRecord trustedOld = new PeerRecord();
                trustedOld.DeviceId = "demo-device-old";
                trustedOld.Name = "DESKTOP-OLD";
                trustedOld.Host = "192.168.1.9";
                trustedOld.Port = 24800;
                trustedOld.Fingerprint = Fingerprint("old");
                trustedOld.LastSeenMs = now - 1000L * 60 * 60 * 26;
                trustedOld.Trusted = true;
                snapshot.Trusted.Add(trustedOld);

                PendingRecord pending = new PendingRecord();
                pending.DeviceId = "demo-device-c";
                pending.Name = "DESKTOP-C";
                pending.Addr = "192.168.1.33:50123";
                pending.Fingerprint = Fingerprint("c");
                pending.RequestedAtMs = now - 12000;
                snapshot.Pending = pending;
            }

            TransferRecord active = new TransferRecord();
            active.Id = 12;
            active.Direction = "send";
            active.Files = 1;
            active.TotalBytes = 1288490188L;
            active.Transferred = 799000000L;
            active.Status = "active";
            active.Detail = "report-2026.pdf";
            snapshot.Transfers.Add(active);

            TransferRecord received = new TransferRecord();
            received.Id = 11;
            received.Direction = "receive";
            received.Files = 3;
            received.TotalBytes = 4194304L;
            received.Transferred = 4194304L;
            received.Status = "done";
            received.Detail = "screenshots.zip + 2 файла";
            snapshot.Transfers.Add(received);

            TransferRecord queued = new TransferRecord();
            queued.Id = 13;
            queued.Direction = "send";
            queued.Files = 12;
            queued.TotalBytes = 367001600L;
            queued.Transferred = 0;
            queued.Status = "pending";
            queued.Detail = "Фото с телефона";
            snapshot.Transfers.Add(queued);

            snapshot.Drag = new DragRecord();
            snapshot.Drag.Active = false;

            string mode = emptyMode == null ? "" : emptyMode;
            if (mode == "nearby" || mode == "all")
            {
                for (int i = snapshot.Discovered.Count - 1; i >= 0; i--)
                {
                    if (!snapshot.Discovered[i].Trusted) snapshot.Discovered.RemoveAt(i);
                }
                snapshot.Pending = null;
            }
            if (mode == "trusted" || mode == "all") snapshot.Trusted.Clear();
            if (mode == "files" || mode == "all") snapshot.Transfers.Clear();
            return snapshot;
        }

        private static string Fingerprint(string seed)
        {
            string hex = "9f2c41ab7d0e6358c1b94427ea0d6f8315c9bd2e77a4410c6d8f0b3e5a192c74";
            string text = "";
            int offset = 0;
            foreach (char c in seed) offset += c;
            for (int i = 0; i < 64; i++)
            {
                text += hex[(i + offset) % hex.Length];
            }
            return "SHA256:" + text;
        }
    }
}
