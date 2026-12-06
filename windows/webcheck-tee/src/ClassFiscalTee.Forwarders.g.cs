// GENERATED from docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs (WebCheck 6.0.8) by
// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.
//
// One forwarding method per public method of WebCheck.ClassFiscal: same name, same
// parameters, same defaults.

namespace PrroWebCheckTee
{
    public partial class ClassFiscalTee
    {
        public bool Initialization(string strFN)
        {
            return (bool)Call("Initialization", strFN);
        }

        public bool Finalization(string strFN)
        {
            return (bool)Call("Finalization", strFN);
        }

        public bool OpenShift(string strXML)
        {
            return (bool)Call("OpenShift", strXML);
        }

        public bool ReportZ(string strXML)
        {
            return (bool)Call("ReportZ", strXML);
        }

        public bool ReportX(string strXML)
        {
            return (bool)Call("ReportX", strXML);
        }

        public bool GetCurrentStatus(string strFN)
        {
            return (bool)Call("GetCurrentStatus", strFN);
        }

        public bool FiscalReceipt(string strXML)
        {
            return (bool)Call("FiscalReceipt", strXML);
        }

        public bool CashInOut(string strFN)
        {
            return (bool)Call("CashInOut", strFN);
        }

        public bool EPZtoCash(string strFN)
        {
            return (bool)Call("EPZtoCash", strFN);
        }

        public string StatusBarXML()
        {
            return (string)Call("StatusBarXML");
        }

        public bool OfflineToOnline(string strFN)
        {
            return (bool)Call("OfflineToOnline", strFN);
        }

        public bool GetOfflineNumbers(string strXML)
        {
            return (bool)Call("GetOfflineNumbers", strXML);
        }

        public bool OnlineToOffline(string strXML)
        {
            return (bool)Call("OnlineToOffline", strXML);
        }

        public bool AddPayForm(string strXML)
        {
            return (bool)Call("AddPayForm", strXML);
        }

        public bool UpdatePayFrom(string strXML)
        {
            return (bool)Call("UpdatePayFrom", strXML);
        }

        public bool AddOperator(string strXML)
        {
            return (bool)Call("AddOperator", strXML);
        }

        public bool AddPRRO(string strXML)
        {
            return (bool)Call("AddPRRO", strXML);
        }

        public bool ApplicationVersionUpdate()
        {
            return (bool)Call("ApplicationVersionUpdate");
        }

        public object ApplicationVersionUpdateS()
        {
            return Call("ApplicationVersionUpdateS");
        }

        public bool ShowWizardNewPro(string strFN = "")
        {
            return (bool)Call("ShowWizardNewPro", strFN);
        }

        public bool ShowWizardNewProDemo()
        {
            return (bool)Call("ShowWizardNewProDemo");
        }

        public bool ShowLicenseCheck()
        {
            return (bool)Call("ShowLicenseCheck");
        }

        public bool ShowCertificate()
        {
            return (bool)Call("ShowCertificate");
        }

        public bool ShowOfflineStatus()
        {
            return (bool)Call("ShowOfflineStatus");
        }

        public bool ShowDataRRO(string strFN = "")
        {
            return (bool)Call("ShowDataRRO", strFN);
        }

        public bool ShowReports(string strFN = "")
        {
            return (bool)Call("ShowReports", strFN);
        }

        public bool ShowReportsDB(string strXML)
        {
            return (bool)Call("ShowReportsDB", strXML);
        }

        public bool ShowOperators(string strFN = "")
        {
            return (bool)Call("ShowOperators", strFN);
        }

        public bool ShowAddPayForm(string strFN = "")
        {
            return (bool)Call("ShowAddPayForm", strFN);
        }

        public bool ShowPrintByCheckFn(string strXML = "", string XMLx = "")
        {
            return (bool)Call("ShowPrintByCheckFn", strXML, XMLx);
        }

        public bool ShoweMailSettings()
        {
            return (bool)Call("ShoweMailSettings");
        }

        public bool ShowSettings()
        {
            return (bool)Call("ShowSettings");
        }

        public bool ShowPeriodReport()
        {
            return (bool)Call("ShowPeriodReport");
        }

        public bool ShowTestErrors()
        {
            return (bool)Call("ShowTestErrors");
        }

        public bool ShowWebchekFooterView()
        {
            return (bool)Call("ShowWebchekFooterView");
        }

        public bool ShowBrowseBusinesses()
        {
            return (bool)Call("ShowBrowseBusinesses");
        }

        public bool GetCheckByFiscalNumber(string strFN)
        {
            return (bool)Call("GetCheckByFiscalNumber", strFN);
        }

        public bool GetSetingsRRO(string strFN)
        {
            return (bool)Call("GetSetingsRRO", strFN);
        }

        public bool GetDocumentsByShift(string strFN)
        {
            return (bool)Call("GetDocumentsByShift", strFN);
        }

        public bool GetShifts(string strFN)
        {
            return (bool)Call("GetShifts", strFN);
        }

        public bool GetPeriodReport(string strXML)
        {
            return (bool)Call("GetPeriodReport", strXML);
        }

        public bool GetCheckFNbyUID(string strXML)
        {
            return (bool)Call("GetCheckFNbyUID", strXML);
        }

        public bool GetCheckcloudurl(string strXML)
        {
            return (bool)Call("GetCheckcloudurl", strXML);
        }

        public string GetStatus()
        {
            return (string)Call("GetStatus");
        }

        public bool WriteSettingsINI(string sFN, string sName, string sValue)
        {
            return (bool)Call("WriteSettingsINI", sFN, sName, sValue);
        }

        public string GetSettingsINI(string sFN, string sName)
        {
            return (string)Call("GetSettingsINI", sFN, sName);
        }

        public bool DeleteDemoBase()
        {
            return (bool)Call("DeleteDemoBase");
        }

        public string StatusFN()
        {
            return (string)Call("StatusFN");
        }

        public bool SetSignSettings(string strXML)
        {
            return (bool)Call("SetSignSettings", strXML);
        }

        public bool Signfileiit(string strXML)
        {
            return (bool)Call("Signfileiit", strXML);
        }

        public bool CreateRow(string FnS, string TinT, string InnT, string NtorgT, string NorgT, string AtorgT, string NewPar = "")
        {
            return (bool)Call("CreateRow", FnS, TinT, InnT, NtorgT, NorgT, AtorgT, NewPar);
        }

        public bool SendMessage(string strXML)
        {
            return (bool)Call("SendMessage", strXML);
        }

        public bool GetShiftStatus(string strXML)
        {
            return (bool)Call("GetShiftStatus", strXML);
        }

        public bool InitializationFormal(string FNstr, string PathBase, string eTin)
        {
            return (bool)Call("InitializationFormal", FNstr, PathBase, eTin);
        }

        public bool OpenShiftTime(string eMinutes)
        {
            return (bool)Call("OpenShiftTime", eMinutes);
        }
    }
}
