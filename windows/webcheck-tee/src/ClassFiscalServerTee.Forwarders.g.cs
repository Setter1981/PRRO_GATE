// GENERATED from windows/webcheck-tee/tools/classfiscalserver_methods.txt by
// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.
//
// One forwarding method per public method of WebCheckServer.ClassFiscal: same name, same
// parameters; a `ref` parameter gets back what the real object left in it.

namespace PrroWebCheckTee
{
    public partial class ClassFiscalServerTee
    {
        public bool Initialization(string strFN)
        {
            return (bool)Call("Initialization", strFN);
        }

        public bool Finalization(string strFN)
        {
            return (bool)Call("Finalization", strFN);
        }

        public bool OpenShift(string strFN)
        {
            return (bool)Call("OpenShift", strFN);
        }

        public bool FiscalReceipt(string strFN)
        {
            return (bool)Call("FiscalReceipt", strFN);
        }

        public bool EPZtoCash(string strFN)
        {
            return (bool)Call("EPZtoCash", strFN);
        }

        public bool ReportZ(string strFN)
        {
            return (bool)Call("ReportZ", strFN);
        }

        public bool ReportX(string strFN)
        {
            return (bool)Call("ReportX", strFN);
        }

        public bool CashInOut(string strFN)
        {
            return (bool)Call("CashInOut", strFN);
        }

        public bool AddPayForm(string strFN)
        {
            return (bool)Call("AddPayForm", strFN);
        }

        public bool UpdatePayFrom(string strFN)
        {
            return (bool)Call("UpdatePayFrom", strFN);
        }

        public bool AddPRRO(string strFN)
        {
            return (bool)Call("AddPRRO", strFN);
        }

        public bool AddOperator(string strFN)
        {
            return (bool)Call("AddOperator", strFN);
        }

        public bool SendMessage(string strFN)
        {
            return (bool)Call("SendMessage", strFN);
        }

        public bool GetCheckcloudurl(string strFN)
        {
            return (bool)Call("GetCheckcloudurl", strFN);
        }

        public string StatusBarXML(string strFN)
        {
            return (string)Call("StatusBarXML", strFN);
        }

        public bool GetCurrentStatus(string strFN)
        {
            return (bool)Call("GetCurrentStatus", strFN);
        }

        public bool GetSetingsRRO(string strFN)
        {
            return (bool)Call("GetSetingsRRO", strFN);
        }

        public bool GetCheck(string strFN)
        {
            return (bool)Call("GetCheck", strFN);
        }

        public bool GetCheckEX(string strFN, ref string xmlS)
        {
            string[] arguments = { strFN, xmlS };
            object result = CallByRef("GetCheckEX", arguments, 1);
            xmlS = arguments[1];
            return (bool)result;
        }

        public bool GetShiftStatusEX(string strFN, ref string xmlS)
        {
            string[] arguments = { strFN, xmlS };
            object result = CallByRef("GetShiftStatusEX", arguments, 1);
            xmlS = arguments[1];
            return (bool)result;
        }

        public bool GetDocumentsByShift(string strFN)
        {
            return (bool)Call("GetDocumentsByShift", strFN);
        }

        public bool GetDocumentsByShiftEX(string strFN, ref string xmlS)
        {
            string[] arguments = { strFN, xmlS };
            object result = CallByRef("GetDocumentsByShiftEX", arguments, 1);
            xmlS = arguments[1];
            return (bool)result;
        }

        public bool GetShifts(string strFN)
        {
            return (bool)Call("GetShifts", strFN);
        }

        public bool GetShiftsEX(string strFN, ref string xmlS)
        {
            string[] arguments = { strFN, xmlS };
            object result = CallByRef("GetShiftsEX", arguments, 1);
            xmlS = arguments[1];
            return (bool)result;
        }

        public bool GetCashEX(string strFN, ref string xmlS)
        {
            string[] arguments = { strFN, xmlS };
            object result = CallByRef("GetCashEX", arguments, 1);
            xmlS = arguments[1];
            return (bool)result;
        }

        public bool GetPeriodReport(string strFN)
        {
            return (bool)Call("GetPeriodReport", strFN);
        }

        public bool GetCheckFNbyUID(string strFN)
        {
            return (bool)Call("GetCheckFNbyUID", strFN);
        }

        public bool OfflineToOnline(string strFN)
        {
            return (bool)Call("OfflineToOnline", strFN);
        }

        public bool GetOfflineNumbers(string strFN)
        {
            return (bool)Call("GetOfflineNumbers", strFN);
        }

        public bool OnlineToOffline(string strFN)
        {
            return (bool)Call("OnlineToOffline", strFN);
        }

        public bool SetSignSettings(string strFN)
        {
            return (bool)Call("SetSignSettings", strFN);
        }
    }
}
