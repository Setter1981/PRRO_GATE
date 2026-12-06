// GENERATED from docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs (WebCheck 6.0.8) by
// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.
//
// A stand-in for the real WebCheck object: the same public methods; each records the call
// and returns what the test told it to.

public partial class FakeWebCheck
{
    public bool Initialization(string strFN)
    {
        return (bool)Answer("Initialization", new string[] { strFN });
    }

    public bool Finalization(string strFN)
    {
        return (bool)Answer("Finalization", new string[] { strFN });
    }

    public bool OpenShift(string strXML)
    {
        return (bool)Answer("OpenShift", new string[] { strXML });
    }

    public bool ReportZ(string strXML)
    {
        return (bool)Answer("ReportZ", new string[] { strXML });
    }

    public bool ReportX(string strXML)
    {
        return (bool)Answer("ReportX", new string[] { strXML });
    }

    public bool GetCurrentStatus(string strFN)
    {
        return (bool)Answer("GetCurrentStatus", new string[] { strFN });
    }

    public bool FiscalReceipt(string strXML)
    {
        return (bool)Answer("FiscalReceipt", new string[] { strXML });
    }

    public bool CashInOut(string strFN)
    {
        return (bool)Answer("CashInOut", new string[] { strFN });
    }

    public bool EPZtoCash(string strFN)
    {
        return (bool)Answer("EPZtoCash", new string[] { strFN });
    }

    public string StatusBarXML()
    {
        return (string)Answer("StatusBarXML", new string[] {  });
    }

    public bool OfflineToOnline(string strFN)
    {
        return (bool)Answer("OfflineToOnline", new string[] { strFN });
    }

    public bool GetOfflineNumbers(string strXML)
    {
        return (bool)Answer("GetOfflineNumbers", new string[] { strXML });
    }

    public bool OnlineToOffline(string strXML)
    {
        return (bool)Answer("OnlineToOffline", new string[] { strXML });
    }

    public bool AddPayForm(string strXML)
    {
        return (bool)Answer("AddPayForm", new string[] { strXML });
    }

    public bool UpdatePayFrom(string strXML)
    {
        return (bool)Answer("UpdatePayFrom", new string[] { strXML });
    }

    public bool AddOperator(string strXML)
    {
        return (bool)Answer("AddOperator", new string[] { strXML });
    }

    public bool AddPRRO(string strXML)
    {
        return (bool)Answer("AddPRRO", new string[] { strXML });
    }

    public bool ApplicationVersionUpdate()
    {
        return (bool)Answer("ApplicationVersionUpdate", new string[] {  });
    }

    public object ApplicationVersionUpdateS()
    {
        return Answer("ApplicationVersionUpdateS", new string[] {  });
    }

    public bool ShowWizardNewPro(string strFN = "")
    {
        return (bool)Answer("ShowWizardNewPro", new string[] { strFN });
    }

    public bool ShowWizardNewProDemo()
    {
        return (bool)Answer("ShowWizardNewProDemo", new string[] {  });
    }

    public bool ShowLicenseCheck()
    {
        return (bool)Answer("ShowLicenseCheck", new string[] {  });
    }

    public bool ShowCertificate()
    {
        return (bool)Answer("ShowCertificate", new string[] {  });
    }

    public bool ShowOfflineStatus()
    {
        return (bool)Answer("ShowOfflineStatus", new string[] {  });
    }

    public bool ShowDataRRO(string strFN = "")
    {
        return (bool)Answer("ShowDataRRO", new string[] { strFN });
    }

    public bool ShowReports(string strFN = "")
    {
        return (bool)Answer("ShowReports", new string[] { strFN });
    }

    public bool ShowReportsDB(string strXML)
    {
        return (bool)Answer("ShowReportsDB", new string[] { strXML });
    }

    public bool ShowOperators(string strFN = "")
    {
        return (bool)Answer("ShowOperators", new string[] { strFN });
    }

    public bool ShowAddPayForm(string strFN = "")
    {
        return (bool)Answer("ShowAddPayForm", new string[] { strFN });
    }

    public bool ShowPrintByCheckFn(string strXML = "", string XMLx = "")
    {
        return (bool)Answer("ShowPrintByCheckFn", new string[] { strXML, XMLx });
    }

    public bool ShoweMailSettings()
    {
        return (bool)Answer("ShoweMailSettings", new string[] {  });
    }

    public bool ShowSettings()
    {
        return (bool)Answer("ShowSettings", new string[] {  });
    }

    public bool ShowPeriodReport()
    {
        return (bool)Answer("ShowPeriodReport", new string[] {  });
    }

    public bool ShowTestErrors()
    {
        return (bool)Answer("ShowTestErrors", new string[] {  });
    }

    public bool ShowWebchekFooterView()
    {
        return (bool)Answer("ShowWebchekFooterView", new string[] {  });
    }

    public bool ShowBrowseBusinesses()
    {
        return (bool)Answer("ShowBrowseBusinesses", new string[] {  });
    }

    public bool GetCheckByFiscalNumber(string strFN)
    {
        return (bool)Answer("GetCheckByFiscalNumber", new string[] { strFN });
    }

    public bool GetSetingsRRO(string strFN)
    {
        return (bool)Answer("GetSetingsRRO", new string[] { strFN });
    }

    public bool GetDocumentsByShift(string strFN)
    {
        return (bool)Answer("GetDocumentsByShift", new string[] { strFN });
    }

    public bool GetShifts(string strFN)
    {
        return (bool)Answer("GetShifts", new string[] { strFN });
    }

    public bool GetPeriodReport(string strXML)
    {
        return (bool)Answer("GetPeriodReport", new string[] { strXML });
    }

    public bool GetCheckFNbyUID(string strXML)
    {
        return (bool)Answer("GetCheckFNbyUID", new string[] { strXML });
    }

    public bool GetCheckcloudurl(string strXML)
    {
        return (bool)Answer("GetCheckcloudurl", new string[] { strXML });
    }

    public string GetStatus()
    {
        return (string)Answer("GetStatus", new string[] {  });
    }

    public bool WriteSettingsINI(string sFN, string sName, string sValue)
    {
        return (bool)Answer("WriteSettingsINI", new string[] { sFN, sName, sValue });
    }

    public string GetSettingsINI(string sFN, string sName)
    {
        return (string)Answer("GetSettingsINI", new string[] { sFN, sName });
    }

    public bool DeleteDemoBase()
    {
        return (bool)Answer("DeleteDemoBase", new string[] {  });
    }

    public string StatusFN()
    {
        return (string)Answer("StatusFN", new string[] {  });
    }

    public bool SetSignSettings(string strXML)
    {
        return (bool)Answer("SetSignSettings", new string[] { strXML });
    }

    public bool Signfileiit(string strXML)
    {
        return (bool)Answer("Signfileiit", new string[] { strXML });
    }

    public bool CreateRow(string FnS, string TinT, string InnT, string NtorgT, string NorgT, string AtorgT, string NewPar = "")
    {
        return (bool)Answer("CreateRow", new string[] { FnS, TinT, InnT, NtorgT, NorgT, AtorgT, NewPar });
    }

    public bool SendMessage(string strXML)
    {
        return (bool)Answer("SendMessage", new string[] { strXML });
    }

    public bool GetShiftStatus(string strXML)
    {
        return (bool)Answer("GetShiftStatus", new string[] { strXML });
    }

    public bool InitializationFormal(string FNstr, string PathBase, string eTin)
    {
        return (bool)Answer("InitializationFormal", new string[] { FNstr, PathBase, eTin });
    }

    public bool OpenShiftTime(string eMinutes)
    {
        return (bool)Answer("OpenShiftTime", new string[] { eMinutes });
    }
}
