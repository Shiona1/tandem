// Loopback JSON-lines client for the engine's control API.
// See docs/CONTROL_API.md: one request per connection, one JSON answer per line.
// This is the only channel the GUI uses to influence or read live state.

using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;

namespace Tandem
{
    /// <summary>One answer from the control API.</summary>
    internal sealed class ControlReply
    {
        /// <summary>The command succeeded.</summary>
        public bool Ok;

        /// <summary>The API answered at all (false means the engine is not listening yet).</summary>
        public bool Reachable;

        /// <summary>Raw English error from the engine, empty if none.</summary>
        public string Error = "";

        /// <summary>Full decoded answer, including <c>ok</c>.</summary>
        public Dictionary<string, object> Data;
    }

    /// <summary>Minimal authenticated client for the local control socket.</summary>
    internal sealed class ControlClient
    {
        private readonly string dataDir;
        private readonly LogStore log;
        private readonly object logGate = new object();
        private int lastPort;
        private string lastTransportLog = "";
        private DateTime lastTransportLogAt = DateTime.MinValue;

        public ControlClient(string dataDir)
            : this(dataDir, null)
        {
        }

        /// <summary>
        /// Creates a client that records transport failures in <paramref name="log"/>.
        /// The log is optional because the control client is also used by tools
        /// that only need a yes/no answer.
        /// </summary>
        public ControlClient(string dataDir, LogStore log)
        {
            this.dataDir = dataDir;
            this.log = log;
        }

        private void Log(string line)
        {
            if (log != null) log.Append(line);
        }

        /// <summary>
        /// Rate-limits repeated transport failures. When the control port is held
        /// by a foreign process every poll times out, and without this the ring
        /// buffer would be full of identical lines when the user opens the log.
        /// </summary>
        private void LogTransport(string message)
        {
            if (log == null) return;
            lock (logGate)
            {
                if (string.Equals(message, lastTransportLog, StringComparison.Ordinal) &&
                    (DateTime.UtcNow - lastTransportLogAt).TotalSeconds < 30)
                {
                    return;
                }
                lastTransportLog = message;
                lastTransportLogAt = DateTime.UtcNow;
            }
            log.Append(message);
        }


        private string PortFile
        {
            get { return Path.Combine(dataDir, "control.port"); }
        }

        private string TokenFile
        {
            get { return Path.Combine(dataDir, "daemon.token"); }
        }

        /// <summary>Whether both control files exist; a cheap pre-check used by the UI.</summary>
        public bool FilesPresent
        {
            get
            {
                try
                {
                    return File.Exists(PortFile) && File.Exists(TokenFile);
                }
                catch (Exception error)
                {
                    Log("control files check failed: " + Errors.Describe(error));
                    return false;
                }
            }
        }

        /// <summary>Reads the port written by the daemon, or 0 when absent/invalid.</summary>
        public int ReadPort()
        {
            try
            {
                if (!File.Exists(PortFile)) return 0;
                string text = File.ReadAllText(PortFile).Trim();
                int port;
                if (!int.TryParse(text, out port)) return 0;
                if (port <= 0 || port > 65535) return 0;
                lastPort = port;
                return port;
            }
            catch (Exception error)
            {
                Log("control.port read failed: " + Errors.Describe(error));
                return 0;
            }
        }

        /// <summary>
        /// Whether a process accepts TCP connections on the loopback
        /// <paramref name="port"/>. A refused connection is a normal answer
        /// ("nothing listens here"), so it is not reported as an error; any other
        /// socket failure is logged because the caller cannot tell it apart from
        /// a dead engine.
        /// </summary>
        public bool IsPortOpen(int port)
        {
            if (port <= 0 || port > 65535) return false;
            TcpClient probe = null;
            try
            {
                probe = new TcpClient();
                probe.NoDelay = true;
                IAsyncResult connecting = probe.BeginConnect(IPAddress.Loopback, port, null, null);
                WaitHandle wait = connecting.AsyncWaitHandle;
                bool connected;
                try
                {
                    connected = wait.WaitOne(300);
                }
                finally
                {
                    wait.Close();
                }
                if (!connected) return false;
                probe.EndConnect(connecting);
                return true;
            }
            catch (SocketException error)
            {
                if (error.SocketErrorCode != SocketError.ConnectionRefused &&
                    error.SocketErrorCode != SocketError.TimedOut &&
                    error.SocketErrorCode != SocketError.NetworkUnreachable)
                {
                    Log("control port probe on " + port + " failed: " + Errors.Describe(error));
                }
                return false;
            }
            catch (ObjectDisposedException error)
            {
                Log("control port probe on " + port + " failed: " + Errors.Describe(error));
                return false;
            }
            finally
            {
                if (probe != null)
                {
                    try { probe.Close(); }
                    catch (Exception error) { Log("control port probe close failed: " + Errors.Describe(error)); }
                }
            }
        }

        /// <summary>
        /// Sends one command. Never throws: transport failures set
        /// <see cref="ControlReply.Reachable"/> to false so the caller can show
        /// the last engine failure and retry.
        /// </summary>
        public ControlReply Send(string command, Dictionary<string, object> arguments)
        {
            ControlReply reply = new ControlReply();
            TcpClient client = null;
            try
            {
                int port = ReadPort();
                if (port == 0) return reply;
                if (!File.Exists(TokenFile)) return reply;
                string token = File.ReadAllText(TokenFile).Trim();
                if (token.Length == 0) return reply;

                Dictionary<string, object> request = new Dictionary<string, object>();
                request["cmd"] = command;
                request["token"] = token;
                if (arguments != null)
                {
                    foreach (KeyValuePair<string, object> pair in arguments)
                    {
                        request[pair.Key] = pair.Value;
                    }
                }
                string payload = new JavaScriptSerializer().Serialize(request) + "\n";

                client = new TcpClient();
                client.NoDelay = true;
                client.ReceiveTimeout = 2500;
                client.SendTimeout = 2500;

                IAsyncResult connecting = client.BeginConnect(IPAddress.Loopback, port, null, null);
                WaitHandle wait = connecting.AsyncWaitHandle;
                bool connected;
                try
                {
                    connected = wait.WaitOne(1500);
                }
                finally
                {
                    wait.Close();
                }
                if (!connected)
                {
                    try { client.Close(); }
                    catch (Exception error) { Log("control connect close failed: " + Errors.Describe(error)); }
                    return reply;
                }
                client.EndConnect(connecting);

                using (NetworkStream stream = client.GetStream())
                {
                    byte[] bytes = Encoding.UTF8.GetBytes(payload);
                    stream.Write(bytes, 0, bytes.Length);
                    stream.Flush();
                    using (StreamReader reader = new StreamReader(stream, Encoding.UTF8, false))
                    {
                        string line = reader.ReadLine();
                        if (string.IsNullOrEmpty(line)) return reply;
                        reply.Reachable = true;
                        Dictionary<string, object> data = null;
                        try
                        {
                            data = new JavaScriptSerializer().Deserialize<Dictionary<string, object>>(line.Trim());
                        }
                        catch (Exception error)
                        {
                            Log("control " + command + " reply is not JSON: " + error.Message);
                            reply.Error = "invalid response";
                            return reply;
                        }
                        reply.Data = data;
                        reply.Ok = Js.Bool(data, "ok");
                        if (!reply.Ok) reply.Error = Js.Str(data, "error");
                    }
                }
            }
            catch (Exception error)
            {
                LogTransport("control " + command + " failed on port " + lastPort + ": " + Errors.Describe(error));
                reply.Reachable = false;
                reply.Ok = false;
                reply.Error = "";
            }
            finally
            {
                if (client != null)
                {
                    try { client.Close(); }
                    catch (Exception error) { Log("control close failed: " + Errors.Describe(error)); }
                }
            }
            return reply;
        }

        /// <summary>Current port, for diagnostics.</summary>
        public int LastPort
        {
            get { return lastPort; }
        }
    }
}
