(() => {
    // buildId: 1644d23bbf31f1ee9feff2df962b060200c66fef
    window.inderesWidgetsToken="v3.local.TEST-TOKEN";
    window.inderesWidgetsBaseUrl="https://europe-west1-inderes-widgets-prod.cloudfunctions.net";
    window.inderesWidgetsAppEngineBaseUrl="https://widgets.inderes.fi";
    window.inderesWidgetsBucketBaseUrl="https://storage.googleapis.com/inderes-widgets-prod-assets";
    window.inderesWidgetsPackagesBucketBaseUrl="https://storage.googleapis.com/inderes-widgets-prod-packages";
    window.inderesWidgetsWhiteLabeling="Inderes";
    
    
    const replaceWidgetsScriptToDiv = () =>{
      const widgetElements = Array.from(document.getElementsByClassName('InderesWidget'));
      widgetElements.forEach(element => {
        if(element.tagName === "SCRIPT"){
          const div = document.createElement('div');
          div.innerHTML = element.innerHTML;
          div.className = "InderesWidget";
          const keys = Object.keys(element.dataset);
          keys.forEach((key) => {
            div.dataset[key] = element.dataset[key];
          });
          element.before(div,element);
          element.remove();
        }
      });
    }

    replaceWidgetsScriptToDiv();
    
    
      const widgetsScriptEntrypoint = document.createElement("script");
      widgetsScriptEntrypoint.src = "https://storage.googleapis.com/inderes-widgets-prod-assets/assets/index-BzODEnve.js";
      widgetsScriptEntrypoint.className = "inderes-widgets-app-file";
      widgetsScriptEntrypoint.type = "module";
      document.body.appendChild(widgetsScriptEntrypoint);

            const widgetsStylesheetEntrypoint0 = document.createElement("link");
            widgetsStylesheetEntrypoint0.type = 'text/css; charset=UTF-8';
            widgetsStylesheetEntrypoint0.href = "https://storage.googleapis.com/inderes-widgets-prod-assets/assets/index-BQuORB1C.css";
            widgetsStylesheetEntrypoint0.rel = "stylesheet";
            widgetsStylesheetEntrypoint0.className = "inderes-widgets-app-file";
            document.body.appendChild(widgetsStylesheetEntrypoint0);
})();
