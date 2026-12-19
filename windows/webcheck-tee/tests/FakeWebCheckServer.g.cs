// GENERATED from windows/webcheck-tee/tools/classfiscalserver_methods.txt by
// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.
//
// A stand-in for the real WebCheckServer.ClassFiscal object: the same public methods; each
// records the call, sets a `ref` parameter and returns what the test told it to.

public partial class FakeWebCheckServer
{
    public bool Initialization(string strFN)
    {
        return (bool)Answer("Initialization", new string[] { strFN });
    }

    public bool Finalization(string strFN)
    {
        return (bool)Answer("Finalization", new string[] { strFN });
    }

    public bool OpenShift(string strFN)
    {
        return (bool)Answer("OpenShift", new string[] { strFN });
    }

    public bool FiscalReceipt(string strFN)
    {
        return (bool)Answer("FiscalReceipt", new string[] { strFN });
    }

    public bool EPZtoCash(string strFN)
    {
        return (bool)Answer("EPZtoCash", new string[] { strFN });
    }

    public bool ReportZ(string strFN)
    {
        return (bool)Answer("ReportZ", new string[] { strFN });
    }

    public bool ReportX(string strFN)
    {
        return (bool)Answer("ReportX", new string[] { strFN });
    }

    public bool CashInOut(string strFN)
    {
        return (bool)Answer("CashInOut", new string[] { strFN });
    }

    public bool AddPayForm(string strFN)
    {
        return (bool)Answer("AddPayForm", new string[] { strFN });
    }

    public bool UpdatePayFrom(string strFN)
    {
        return (bool)Answer("UpdatePayFrom", new string[] { strFN });
    }

    public bool AddPRRO(string strFN)
    {
        return (bool)Answer("AddPRRO", new string[] { strFN });
    }

    public bool AddOperator(string strFN)
    {
        return (bool)Answer("AddOperator", new string[] { strFN });
    }

    public bool SendMessage(string strFN)
    {
        return (bool)Answer("SendMessage", new string[] { strFN });
    }

    public bool GetCheckcloudurl(string strFN)
    {
        return (bool)Answer("GetCheckcloudurl", new string[] { strFN });
    }

    public string StatusBarXML(string strFN)
    {
        return (string)Answer("StatusBarXML", new string[] { strFN });
    }

    public bool GetCurrentStatus(string strFN)
    {
        return (bool)Answer("GetCurrentStatus", new string[] { strFN });
    }

    public bool GetSetingsRRO(string strFN)
    {
        return (bool)Answer("GetSetingsRRO", new string[] { strFN });
    }

    public bool GetCheck(string strFN)
    {
        return (bool)Answer("GetCheck", new string[] { strFN });
    }

    public bool GetCheckEX(string strFN, ref string xmlS)
    {
        string[] arguments = { strFN, xmlS };
        xmlS = Output("GetCheckEX", "xmlS", xmlS);
        return (bool)Answer("GetCheckEX", arguments);
    }

    public bool GetShiftStatusEX(string strFN, ref string xmlS)
    {
        string[] arguments = { strFN, xmlS };
        xmlS = Output("GetShiftStatusEX", "xmlS", xmlS);
        return (bool)Answer("GetShiftStatusEX", arguments);
    }

    public bool GetDocumentsByShift(string strFN)
    {
        return (bool)Answer("GetDocumentsByShift", new string[] { strFN });
    }

    public bool GetDocumentsByShiftEX(string strFN, ref string xmlS)
    {
        string[] arguments = { strFN, xmlS };
        xmlS = Output("GetDocumentsByShiftEX", "xmlS", xmlS);
        return (bool)Answer("GetDocumentsByShiftEX", arguments);
    }

    public bool GetShifts(string strFN)
    {
        return (bool)Answer("GetShifts", new string[] { strFN });
    }

    public bool GetShiftsEX(string strFN, ref string xmlS)
    {
        string[] arguments = { strFN, xmlS };
        xmlS = Output("GetShiftsEX", "xmlS", xmlS);
        return (bool)Answer("GetShiftsEX", arguments);
    }

    public bool GetCashEX(string strFN, ref string xmlS)
    {
        string[] arguments = { strFN, xmlS };
        xmlS = Output("GetCashEX", "xmlS", xmlS);
        return (bool)Answer("GetCashEX", arguments);
    }

    public bool GetPeriodReport(string strFN)
    {
        return (bool)Answer("GetPeriodReport", new string[] { strFN });
    }

    public bool GetCheckFNbyUID(string strFN)
    {
        return (bool)Answer("GetCheckFNbyUID", new string[] { strFN });
    }

    public bool OfflineToOnline(string strFN)
    {
        return (bool)Answer("OfflineToOnline", new string[] { strFN });
    }

    public bool GetOfflineNumbers(string strFN)
    {
        return (bool)Answer("GetOfflineNumbers", new string[] { strFN });
    }

    public bool OnlineToOffline(string strFN)
    {
        return (bool)Answer("OnlineToOffline", new string[] { strFN });
    }

    public bool SetSignSettings(string strFN)
    {
        return (bool)Answer("SetSignSettings", new string[] { strFN });
    }
}
